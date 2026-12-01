//! Tools the agent can ask for. The model proposes; this code decides and executes.

use anyhow::{Context, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// How far ahead a booking can be made.
const MAX_DAYS_AHEAD: i32 = 60;
/// Confirmed bookings one phone can hold on the same day.
const MAX_BOOKINGS_PER_DAY: i64 = 3;

/// Who is talking. Never comes from the model: the server sets it.
pub struct Ctx {
    pub business_id: Uuid,
    pub phone: String,
}

/// JSON Schema for each tool, as the API expects it.
pub fn definitions() -> Value {
    json!([
        {
            "name": "check_availability",
            "description": "Lists the free courts for a date, start time and duration. Always use it before offering a time slot.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "date": { "type": "string", "description": "YYYY-MM-DD" },
                    "start_time": { "type": "string", "description": "HH:MM in 24h" },
                    "duration_min": { "type": "integer", "description": "Duration in minutes. Defaults to 60." },
                    "court_type": { "type": "string", "description": "Court type: futbol5, futbol7, volley... Omit if the customer didn't say." }
                },
                "required": ["date", "start_time"]
            }
        },
        {
            "name": "create_booking",
            "description": "Creates a confirmed booking. Only after the customer accepted the court, date and time. It checks by itself that the slot is still free, so there is no need to call check_availability again first.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "court_name": { "type": "string", "description": "Court name exactly as check_availability returns it, e.g. 'Fútbol 5 - Cancha 1'" },
                    "date": { "type": "string", "description": "YYYY-MM-DD" },
                    "start_time": { "type": "string", "description": "HH:MM in 24h" },
                    "duration_min": { "type": "integer", "description": "Defaults to 60." },
                    "customer_name": { "type": "string" }
                },
                "required": ["court_name", "date", "start_time", "customer_name"]
            }
        },
        {
            "name": "my_bookings",
            "description": "Lists the upcoming confirmed bookings of the customer who is writing.",
            "input_schema": { "type": "object", "properties": {} }
        },
        {
            "name": "cancel_booking",
            "description": "Cancels a booking of the customer who is writing. Confirm with the customer before calling it.",
            "input_schema": {
                "type": "object",
                "properties": { "booking_id": { "type": "string" } },
                "required": ["booking_id"]
            }
        }
    ])
}

pub async fn execute(db: &PgPool, ctx: &Ctx, name: &str, input: &Value) -> anyhow::Result<Value> {
    run(db, ctx, name, input).await.map_err(|e| {
        // Database errors stay in our logs; the model (and so the customer) gets a generic message.
        if e.chain().any(|c| c.is::<sqlx::Error>()) {
            tracing::error!(tool = name, "database error: {e:#}");
            anyhow!("internal error; ask the customer to try again in a moment")
        } else {
            e
        }
    })
}

async fn run(db: &PgPool, ctx: &Ctx, name: &str, input: &Value) -> anyhow::Result<Value> {
    match name {
        "check_availability" => check_availability(db, ctx, parse(input)?).await,
        "create_booking" => create_booking(db, ctx, parse(input)?).await,
        "my_bookings" => my_bookings(db, ctx).await,
        "cancel_booking" => cancel_booking(db, ctx, parse(input)?).await,
        other => bail!("unknown tool: {other}"),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(input: &Value) -> anyhow::Result<T> {
    serde_json::from_value(input.clone()).context("invalid parameters")
}

fn validate_date_time(date: &str, time: &str) -> anyhow::Result<()> {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").context("date must be YYYY-MM-DD")?;
    chrono::NaiveTime::parse_from_str(time, "%H:%M").context("time must be HH:MM (24h)")?;
    Ok(())
}

fn duration(d: Option<i32>) -> anyhow::Result<i32> {
    let d = d.unwrap_or(60);
    if !(30..=240).contains(&d) || d % 30 != 0 {
        bail!("duration must be a multiple of 30 minutes, between 30 and 240");
    }
    Ok(d)
}

// Shared SQL fragment: builds the [start, end) range in the business's timezone.
// $d = date (text), $t = time (text), $m = duration in minutes (int)
macro_rules! slot_sql {
    ($d:literal, $t:literal, $m:literal) => {
        concat!(
            "tstzrange((",
            $d,
            "::date + ",
            $t,
            "::time) at time zone b.timezone, ",
            "(",
            $d,
            "::date + ",
            $t,
            "::time + make_interval(mins => ",
            $m,
            ")) at time zone b.timezone, '[)')"
        )
    };
}

// ---------- check_availability ----------

#[derive(Deserialize)]
struct AvailabilityInput {
    date: String,
    start_time: String,
    duration_min: Option<i32>,
    court_type: Option<String>,
}

async fn check_availability(
    db: &PgPool,
    ctx: &Ctx,
    i: AvailabilityInput,
) -> anyhow::Result<Value> {
    validate_date_time(&i.date, &i.start_time)?;
    let dur = duration(i.duration_min)?;
    validate_business_hours(db, ctx, &i.date, &i.start_time, dur).await?;

    let rows: Vec<(String, String, i32)> = sqlx::query_as(concat!(
        "select c.name, c.court_type, c.price_per_hour
         from courts c join businesses b on b.id = c.business_id
         where c.business_id = $1
           and ($2::text is null or c.court_type = $2)
           and not exists (
               select 1 from bookings k
               where k.court_id = c.id and k.status = 'confirmed'
                 and k.slot && ",
        slot_sql!("$3", "$4", "$5"),
        "
           )
         order by c.name"
    ))
    .bind(ctx.business_id)
    .bind(&i.court_type)
    .bind(&i.date)
    .bind(&i.start_time)
    .bind(dur)
    .fetch_all(db)
    .await?;

    let available: Vec<Value> = rows
        .into_iter()
        .map(|(name, court_type, price)| {
            json!({ "name": name, "court_type": court_type,
                    "total_price": price as i64 * dur as i64 / 60 })
        })
        .collect();

    Ok(json!({
        "date": i.date, "start_time": i.start_time, "duration_min": dur,
        "available_courts": available
    }))
}

async fn validate_business_hours(
    db: &PgPool,
    ctx: &Ctx,
    date: &str,
    time: &str,
    dur: i32,
) -> anyhow::Result<()> {
    let (open, in_future, within_horizon): (bool, bool, bool) = sqlx::query_as(
        "select $3::time >= b.opening_time
                and ($3::time + make_interval(mins => $4)) <= b.closing_time
                and ($3::time + make_interval(mins => $4)) > $3::time,
                ($2::date + $3::time) at time zone b.timezone > now(),
                $2::date <= (now() at time zone b.timezone)::date + $5
         from businesses b where b.id = $1",
    )
    .bind(ctx.business_id)
    .bind(date)
    .bind(time)
    .bind(dur)
    .bind(MAX_DAYS_AHEAD)
    .fetch_one(db)
    .await?;

    if !in_future {
        bail!("that time slot is already in the past");
    }
    if !within_horizon {
        bail!("bookings can only be made up to {MAX_DAYS_AHEAD} days ahead");
    }
    if !open {
        bail!("that time slot is outside the business's opening hours");
    }
    Ok(())
}

// ---------- create_booking ----------

#[derive(Deserialize)]
struct BookingInput {
    court_name: String,
    date: String,
    start_time: String,
    duration_min: Option<i32>,
    customer_name: String,
}

async fn create_booking(db: &PgPool, ctx: &Ctx, i: BookingInput) -> anyhow::Result<Value> {
    validate_date_time(&i.date, &i.start_time)?;
    let dur = duration(i.duration_min)?;
    if i.court_name.trim().is_empty() {
        bail!("missing court name");
    }
    if i.customer_name.trim().is_empty() {
        bail!("missing customer name");
    }
    validate_business_hours(db, ctx, &i.date, &i.start_time, dur).await?;

    // A customer's messages are processed one at a time, so this check can't race with itself.
    let same_day: i64 = sqlx::query_scalar(
        "select count(*) from bookings k join businesses b on b.id = k.business_id
         where k.business_id = $1 and k.customer_phone = $2 and k.status = 'confirmed'
           and (lower(k.slot) at time zone b.timezone)::date = $3::date",
    )
    .bind(ctx.business_id)
    .bind(&ctx.phone)
    .bind(&i.date)
    .fetch_one(db)
    .await?;
    if same_day >= MAX_BOOKINGS_PER_DAY {
        bail!("this customer already has {MAX_BOOKINGS_PER_DAY} bookings that day, which is the maximum");
    }

    // The court is looked up by name inside this business only (otherwise it inserts nothing).
    // The `no_overlapping_bookings` constraint guarantees there are no double bookings.
    let res = sqlx::query_as::<_, (Uuid, String, i32)>(concat!(
        "insert into bookings (business_id, court_id, slot, customer_name, customer_phone)
         select b.id, c.id, ", slot_sql!("$3", "$4", "$5"), ", $6, $7
         from courts c join businesses b on b.id = c.business_id
         where b.id = $1 and lower(c.name) = lower($2)
         returning id, (select name from courts where id = court_id), (select price_per_hour from courts where id = court_id)"
    ))
    .bind(ctx.business_id)
    .bind(i.court_name.trim())
    .bind(&i.date)
    .bind(&i.start_time)
    .bind(dur)
    .bind(i.customer_name.trim())
    .bind(&ctx.phone)
    .fetch_optional(db)
    .await;

    match res {
        Ok(Some((id, court, price))) => Ok(json!({
            "ok": true, "booking_id": id, "court": court, "date": i.date,
            "start_time": i.start_time, "duration_min": dur,
            "total_price": price as i64 * dur as i64 / 60,
        })),
        Ok(None) => bail!("no court with that name in this business; use a name returned by check_availability"),
        // 23P01 = exclusion_violation: someone else booked that slot first.
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23P01") => {
            bail!("that time slot was just booked by someone else; check availability again")
        }
        Err(e) => Err(e.into()),
    }
}

// ---------- my_bookings ----------

async fn my_bookings(db: &PgPool, ctx: &Ctx) -> anyhow::Result<Value> {
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "select k.id, c.name,
                to_char(lower(k.slot) at time zone b.timezone, 'YYYY-MM-DD HH24:MI'),
                to_char(upper(k.slot) at time zone b.timezone, 'HH24:MI')
         from bookings k
         join courts c on c.id = k.court_id
         join businesses b on b.id = k.business_id
         where k.business_id = $1 and k.customer_phone = $2
           and k.status = 'confirmed' and lower(k.slot) > now()
         order by lower(k.slot)",
    )
    .bind(ctx.business_id)
    .bind(&ctx.phone)
    .fetch_all(db)
    .await?;

    let bookings: Vec<Value> = rows
        .into_iter()
        .map(|(id, court, start, end)| {
            json!({ "booking_id": id, "court": court, "start": start, "end": end })
        })
        .collect();
    Ok(json!({ "bookings": bookings }))
}

// ---------- cancel_booking ----------

#[derive(Deserialize)]
struct CancelInput {
    booking_id: String,
}

async fn cancel_booking(db: &PgPool, ctx: &Ctx, i: CancelInput) -> anyhow::Result<Value> {
    let id: Uuid = i
        .booking_id
        .parse()
        .map_err(|_| anyhow!("invalid booking_id"))?;
    // Customers can only cancel their own bookings, in this business, that haven't started.
    let rows = sqlx::query(
        "update bookings set status = 'cancelled'
         where id = $1 and business_id = $2 and customer_phone = $3
           and status = 'confirmed' and lower(slot) > now()",
    )
    .bind(id)
    .bind(ctx.business_id)
    .bind(&ctx.phone)
    .execute(db)
    .await?
    .rows_affected();

    if rows == 0 {
        bail!("no active booking with that id was found for this phone number");
    }
    Ok(json!({ "ok": true, "booking_id": id, "status": "cancelled" }))
}

#[cfg(test)]
mod tests {
    //! Requires DATABASE_URL pointing to a database with the migrations applied.
    //! cargo test -- --nocapture
    use super::*;

    async fn setup() -> (PgPool, Ctx) {
        dotenvy::dotenv().ok();
        let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let business_id: Uuid = sqlx::query_scalar("select id from businesses limit 1")
            .fetch_one(&db)
            .await
            .unwrap();
        let phone = format!("test-{}", Uuid::new_v4());
        (db, Ctx { business_id, phone })
    }

    fn days_ahead(n: i64) -> String {
        (chrono::Utc::now() + chrono::Duration::days(n))
            .format("%Y-%m-%d")
            .to_string()
    }

    fn tomorrow() -> String {
        days_ahead(1)
    }

    #[tokio::test]
    async fn full_booking_flow() {
        let (db, ctx) = setup().await;
        // Random hour so the test can run several times without collisions.
        let hour = format!("{:02}:00", 9 + (Uuid::new_v4().as_u128() % 12) as u32);
        let d = tomorrow();

        let avail = execute(
            &db,
            &ctx,
            "check_availability",
            &json!({"date": d, "start_time": hour, "court_type": "futbol5"}),
        )
        .await
        .unwrap();
        let free = avail["available_courts"].as_array().unwrap().len();
        assert!(free >= 1, "{avail}");
        let court_name = avail["available_courts"][0]["name"]
            .as_str()
            .unwrap()
            .to_string();

        let b = execute(
            &db,
            &ctx,
            "create_booking",
            &json!({
                "court_name": court_name, "date": d, "start_time": hour, "customer_name": "Juan"
            }),
        )
        .await
        .unwrap();
        assert_eq!(b["ok"], true);

        // The same court is no longer free
        let avail2 = execute(
            &db,
            &ctx,
            "check_availability",
            &json!({"date": d, "start_time": hour, "court_type": "futbol5"}),
        )
        .await
        .unwrap();
        assert_eq!(
            avail2["available_courts"].as_array().unwrap().len(),
            free - 1
        );

        // Double booking (even overlapping by half an hour) -> rejected by Postgres
        let half = format!("{}:30", &hour[..2]);
        let double = execute(
            &db,
            &ctx,
            "create_booking",
            &json!({
                "court_name": court_name, "date": d, "start_time": half, "customer_name": "Pedro"
            }),
        )
        .await;
        assert!(format!("{:#}", double.unwrap_err()).contains("just booked"));

        // My bookings and cancellation
        let mine = execute(&db, &ctx, "my_bookings", &json!({}))
            .await
            .unwrap();
        assert_eq!(mine["bookings"].as_array().unwrap().len(), 1);
        let bid = b["booking_id"].as_str().unwrap();

        let other = Ctx {
            business_id: ctx.business_id,
            phone: "other-number".into(),
        };
        assert!(
            execute(&db, &other, "cancel_booking", &json!({"booking_id": bid}))
                .await
                .is_err(),
            "cannot cancel someone else's booking"
        );

        let c = execute(&db, &ctx, "cancel_booking", &json!({"booking_id": bid}))
            .await
            .unwrap();
        assert_eq!(c["status"], "cancelled");
    }

    #[tokio::test]
    async fn rejects_invalid_times() {
        let (db, ctx) = setup().await;
        let cases = [
            (
                json!({"date": "2020-01-01", "start_time": "20:00"}),
                "in the past",
            ),
            (
                json!({"date": tomorrow(), "start_time": "06:00"}),
                "outside the business",
            ),
            (
                json!({"date": tomorrow(), "start_time": "22:30", "duration_min": 60}),
                "outside the business",
            ),
            (
                json!({"date": "30/11/2026", "start_time": "20:00"}),
                "YYYY-MM-DD",
            ),
            (json!({"date": tomorrow(), "start_time": "8pm"}), "HH:MM"),
            (
                json!({"date": tomorrow(), "start_time": "20:00", "duration_min": 45}),
                "multiple of 30",
            ),
            (
                json!({"date": days_ahead(62), "start_time": "20:00"}),
                "days ahead",
            ),
        ];
        for (input, expected) in cases {
            let e = execute(&db, &ctx, "check_availability", &input)
                .await
                .unwrap_err();
            assert!(format!("{e:#}").contains(expected), "{input} -> {e:#}");
        }
    }

    #[tokio::test]
    async fn limits_bookings_per_day() {
        let (db, ctx) = setup().await;
        let d = days_ahead(30);
        let book = |hour: &str| {
            json!({"court_name": "Volley - Cancha 1", "date": d, "start_time": hour, "customer_name": "Ana"})
        };

        for hour in ["09:00", "10:00", "11:00"] {
            let r = execute(&db, &ctx, "create_booking", &book(hour)).await.unwrap();
            assert_eq!(r["ok"], true);
        }
        let fourth = execute(&db, &ctx, "create_booking", &book("12:00")).await;
        assert!(format!("{:#}", fourth.unwrap_err()).contains("maximum"));

        // Clean up so the test can run again.
        let mine = execute(&db, &ctx, "my_bookings", &json!({})).await.unwrap();
        for b in mine["bookings"].as_array().unwrap() {
            execute(&db, &ctx, "cancel_booking", &json!({"booking_id": b["booking_id"]}))
                .await
                .unwrap();
        }
    }
}
