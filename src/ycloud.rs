//! YCloud: webhook (customer messages and echoes of what the staff sends from their app)
//! and outgoing messages.
//! Docs: https://docs.ycloud.com (Webhooks, WhatsApp Business App coexistence)

use anyhow::bail;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

use crate::{
    AppState,
    inbound::{self, normalize_phone},
};

const SIGNATURE_TOLERANCE_SECS: i64 = 300;

pub async fn receive(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let header = headers
        .get("ycloud-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let secret = &st.cfg.ycloud_webhook_secret;
    if !valid_signature(secret, header, &body, chrono::Utc::now().timestamp()) {
        tracing::warn!("YCloud webhook with invalid signature");
        return StatusCode::UNAUTHORIZED;
    }

    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };

    // Reply 200 right away; the heavy work (LLM) runs in the background.
    tokio::spawn(async move {
        if let Err(e) = process(&st, event).await {
            tracing::error!("error processing YCloud event: {e:#}");
        }
    });
    StatusCode::OK
}

/// Header: `YCloud-Signature: t=TIMESTAMP,s=HEX`.
/// Signature = HMAC-SHA256(secret, "{t}." + raw body), hex-encoded.
pub fn valid_signature(secret: &str, header: &str, body: &[u8], now: i64) -> bool {
    let mut t = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => t = Some(v),
            Some(("s", v)) => signatures.push(v),
            _ => {}
        }
    }
    let Some(t) = t else { return false };
    let Ok(ts) = t.parse::<i64>() else {
        return false;
    };
    if (now - ts).abs() > SIGNATURE_TOLERANCE_SECS {
        return false;
    }

    signatures
        .into_iter()
        .filter_map(|s| hex::decode(s).ok())
        .any(|sig| {
            let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
                return false;
            };
            mac.update(t.as_bytes());
            mac.update(b".");
            mac.update(body);
            mac.verify_slice(&sig).is_ok() // constant-time comparison
        })
}

async fn process(st: &AppState, ev: Value) -> anyhow::Result<()> {
    let Some(event_id) = ev["id"].as_str() else {
        return Ok(());
    };
    if !inbound::first_time(st, event_id).await? {
        return Ok(());
    }

    match ev["type"].as_str() {
        // A customer wrote to the business.
        Some("whatsapp.inbound_message.received") => {
            let m = &ev["whatsappInboundMessage"];
            if m.get("groupId").is_some_and(|g| !g.is_null()) {
                return Ok(()); // ignore groups
            }
            let (Some(business_number), Some(customer)) = (m["to"].as_str(), m["from"].as_str())
            else {
                return Ok(());
            };
            let Some(business_id) = business_by_number(st, business_number).await? else {
                tracing::warn!("message for a number that belongs to no business: {business_number}");
                return Ok(());
            };
            inbound::customer_message(st, business_id, business_number, customer, text_of(m)).await
        }

        // The staff wrote from the WhatsApp Business App (coexistence).
        Some("whatsapp.smb.message.echoes") => {
            let m = &ev["whatsappMessage"];
            let (Some(business_number), Some(customer)) = (m["from"].as_str(), m["to"].as_str())
            else {
                return Ok(());
            };
            let Some(business_id) = business_by_number(st, business_number).await? else {
                return Ok(());
            };
            inbound::staff_message(st, business_id, customer, text_of(m)).await
        }

        _ => Ok(()), // other events (delivery statuses, etc.) are not used for now
    }
}

fn text_of(m: &Value) -> Option<&str> {
    (m["type"] == "text")
        .then(|| m["text"]["body"].as_str())
        .flatten()
}

async fn business_by_number(st: &AppState, number: &str) -> anyhow::Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("select id from businesses where wa_number = $1")
            .bind(normalize_phone(number))
            .fetch_optional(&st.db)
            .await?,
    )
}

/// Sends a text message from the business's number to a customer.
pub async fn send_text(
    st: &AppState,
    business_number: &str,
    to: &str,
    text: &str,
) -> anyhow::Result<()> {
    let Some(key) = &st.cfg.ycloud_api_key else {
        tracing::warn!("YCLOUD_API_KEY not set; reply not sent");
        return Ok(());
    };
    let resp = st
        .http
        .post("https://api.ycloud.com/v2/whatsapp/messages/sendDirectly")
        .header("X-API-Key", key)
        .json(&json!({
            "from": format!("+{}", normalize_phone(business_number)),
            "to": format!("+{}", normalize_phone(to)),
            "type": "text",
            "text": { "body": text }
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body: String = resp.text().await.unwrap_or_default().chars().take(300).collect();
        bail!("YCloud responded {status}: {body}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, t: i64, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn verifies_signature() {
        let body = br#"{"id":"evt_1","type":"whatsapp.inbound_message.received"}"#;
        let t = 1_700_000_000;
        let s = sign("secret", t, body);

        assert!(valid_signature("secret", &format!("t={t},s={s}"), body, t + 10));
        assert!(
            !valid_signature("other", &format!("t={t},s={s}"), body, t),
            "wrong secret"
        );
        assert!(
            !valid_signature("secret", &format!("t={t},s={s}"), b"{}", t),
            "tampered body"
        );
        assert!(
            !valid_signature("secret", &format!("t={t},s={s}"), body, t + 301),
            "too old"
        );
        assert!(!valid_signature("secret", "garbage", body, t));
    }
}
