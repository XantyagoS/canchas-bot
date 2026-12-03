//! What to do with a customer's message, and what to do when the business staff
//! writes by hand. Transport details (webhook parsing, sending) live in `ycloud.rs`.

use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::{
    AppState, agent,
    batcher::{Batch, Key},
    ycloud,
};

/// "+57 300-111 2233" -> "573001112233"
pub fn normalize_phone(phone: &str) -> String {
    phone.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Longest a batch waits for the customer to stop typing, even if they keep sending messages.
const MAX_BATCH_WAIT: Duration = Duration::from_secs(10);
/// Longer customer text is cut before reaching the model (cost control).
const MAX_INPUT_CHARS: usize = 1000;
/// WhatsApp rejects longer messages.
const MAX_REPLY_CHARS: usize = 4000;
/// Bot replies per customer per hour; beyond this the bot stays quiet (cost control).
const MAX_REPLIES_PER_HOUR: i64 = 30;

/// "573001234567" -> "***4567": enough to tell customers apart in logs without storing their number.
pub fn mask_phone(phone: &str) -> String {
    let tail: String = phone.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("***{tail}")
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// A customer wrote to the business. `text` is None for non-text messages (audio, image...).
/// The message is queued; a per-customer worker groups messages sent in a row and replies once.
pub async fn customer_message(
    st: &AppState,
    business_id: Uuid,
    business_number: &str,
    customer: &str,
    text: Option<&str>,
) -> anyhow::Result<()> {
    let key = (business_id, normalize_phone(customer));
    // Non-text messages (audio, images, stickers, location...) get no reply at all:
    // the staff sees them in the WhatsApp Business App and can answer by hand.
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        tracing::info!(customer = %mask_phone(&key.1), "non-text message ignored");
        return Ok(());
    };
    tracing::info!(customer = %mask_phone(&key.1), "incoming message");
    if st.batcher.push(key.clone(), business_number, Some(text.to_owned())) {
        let st = st.clone();
        tokio::spawn(async move { run_worker(st, key).await });
    }
    Ok(())
}

/// Processes one customer's messages, one batch at a time, until nothing is left.
async fn run_worker(st: AppState, key: Key) {
    loop {
        // Wait until the customer has been quiet for `batch_quiet` (capped by MAX_BATCH_WAIT).
        let waiting_since = Instant::now();
        while let Some(left) = st.batcher.wait_left(&key, st.cfg.batch_quiet) {
            let budget = MAX_BATCH_WAIT.saturating_sub(waiting_since.elapsed());
            if budget.is_zero() {
                break;
            }
            tokio::time::sleep(left.min(budget)).await;
        }

        let Some(batch) = st.batcher.take(&key) else {
            return;
        };
        // Run it as its own task so a panic can't kill this worker and leave the
        // customer stuck as "in progress" (never answered again until a restart).
        let (st2, key2) = (st.clone(), key.clone());
        match tokio::spawn(async move { reply_to_batch(&st2, &key2, batch).await }).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(customer = %mask_phone(&key.1), "error replying: {e:#}"),
            Err(e) => tracing::error!(customer = %mask_phone(&key.1), "reply task panicked: {e}"),
        }
    }
}

async fn reply_to_batch(st: &AppState, key: &Key, batch: Batch) -> anyhow::Result<()> {
    let (business_id, customer) = (key.0, key.1.as_str());
    let masked = mask_phone(customer);
    // Several messages in a row become one turn for the agent.
    let text = truncate(&batch.texts.join("\n"), MAX_INPUT_CHARS);
    if text.is_empty() {
        return Ok(()); // only non-text messages: nothing to answer
    }

    if is_paused(st, business_id, customer).await? {
        // The staff is handling this customer: keep the messages as context and stay quiet.
        if !text.is_empty() {
            agent::save(st, business_id, customer, "user", &text).await?;
        }
        tracing::info!(customer = %masked, "bot paused for this customer; not replying");
        return Ok(());
    }

    if replies_last_hour(st, business_id, customer).await? >= MAX_REPLIES_PER_HOUR {
        tracing::warn!(customer = %masked, "reply limit per hour reached; not replying");
        return Ok(());
    }

    // Customer-facing text stays in Colombian Spanish.
    let reply = match agent::respond(st, business_id, customer, &text).await {
        Ok(r) => truncate(&r, MAX_REPLY_CHARS),
        Err(e) => {
            tracing::error!("agent error: {e:#}");
            "Uy, tuve un problema procesando tu mensaje. ¿Me lo repites en un momento?".into()
        }
    };

    ycloud::send_text(st, &batch.business_number, customer, &reply).await?;
    tracing::info!(
        customer = %masked,
        messages = batch.texts.len() + usize::from(batch.had_non_text),
        total_ms = batch.first_at.elapsed().as_millis() as u64,
        "reply sent"
    );
    Ok(())
}

/// The staff wrote to a customer from the WhatsApp Business App (echo).
/// Save the message so the agent has context, and pause the bot for that customer.
pub async fn staff_message(
    st: &AppState,
    business_id: Uuid,
    customer: &str,
    text: Option<&str>,
) -> anyhow::Result<()> {
    let customer = normalize_phone(customer);
    if let Some(t) = text {
        let note = format!("{}{t}", agent::STAFF_NOTE_PREFIX);
        agent::save(st, business_id, &customer, "assistant", &note).await?;
    }
    sqlx::query(
        "insert into bot_pauses (business_id, customer_phone, until)
         values ($1, $2, now() + make_interval(mins => $3))
         on conflict (business_id, customer_phone) do update set until = excluded.until",
    )
    .bind(business_id)
    .bind(&customer)
    .bind(st.cfg.bot_pause_min)
    .execute(&st.db)
    .await?;
    tracing::info!(customer = %mask_phone(&customer), minutes = st.cfg.bot_pause_min, "staff replied; bot paused");
    Ok(())
}

pub async fn is_paused(st: &AppState, business_id: Uuid, customer: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "select exists(select 1 from bot_pauses
                       where business_id = $1 and customer_phone = $2 and until > now())",
    )
    .bind(business_id)
    .bind(customer)
    .fetch_one(&st.db)
    .await?)
}

/// Bot replies to this customer in the last hour (staff notes don't count).
async fn replies_last_hour(st: &AppState, business_id: Uuid, customer: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from messages
         where business_id = $1 and customer_phone = $2 and role = 'assistant'
           and created_at > now() - interval '1 hour'
           and not starts_with(content, $3)",
    )
    .bind(business_id)
    .bind(customer)
    .bind(agent::STAFF_NOTE_PREFIX)
    .fetch_one(&st.db)
    .await?)
}

/// Event deduplication (YCloud retries). true = first time we see this event.
pub async fn first_time(st: &AppState, event_id: &str) -> anyhow::Result<bool> {
    Ok(
        sqlx::query("insert into processed_events (event_id) values ($1) on conflict do nothing")
            .bind(event_id)
            .execute(&st.db)
            .await?
            .rows_affected()
            == 1,
    )
}
