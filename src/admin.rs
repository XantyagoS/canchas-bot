//! Minimal bookings pages: upcoming confirmed bookings, live from the database.
//! - `/admin/{token}`: one business only, via its private link (`businesses.admin_token`).
//!   For the business owner.
//! - `/admin`: every business, behind HTTP Basic auth (any username, password =
//!   ADMIN_PASSWORD). For the operator; the route only answers when ADMIN_PASSWORD is set.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use base64::Engine;
use chrono::{Datelike, NaiveDate};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;

pub const MIN_PASSWORD_LEN: usize = 12;

pub async fn bookings_page(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(expected) = st.cfg.admin_password.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !authorized(&headers, expected) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, r#"Basic realm="canchas", charset="UTF-8""#)],
            "Unauthorized",
        )
            .into_response();
    }

    match load(&st, None).await {
        Ok(rows) => page(render(&rows, None)),
        Err(e) => {
            tracing::error!("admin page: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Error loading bookings").into_response()
        }
    }
}

/// One business's bookings, via its private link.
pub async fn business_page(State(st): State<AppState>, Path(token): Path<String>) -> Response {
    // Tokens are 48 hex chars; anything else is not worth a database query.
    if token.len() != 48 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let business: Option<(Uuid, String)> =
        match sqlx::query_as("select id, name from businesses where admin_token = $1")
            .bind(&token)
            .fetch_optional(&st.db)
            .await
        {
            Ok(b) => b,
            Err(e) => {
                tracing::error!("business page: {e:#}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "Error").into_response();
            }
        };
    let Some((id, name)) = business else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match load(&st, Some(id)).await {
        Ok(rows) => page(render(&rows, Some(&name))),
        Err(e) => {
            tracing::error!("business page: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Error loading bookings").into_response()
        }
    }
}

/// These pages hold customer data and, for business links, a secret in the URL:
/// never cache them, never index them, never send the URL to other sites as a referrer.
fn page(html: String) -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::HeaderName::from_static("x-robots-tag"), "noindex, nofollow"),
        ],
        Html(html),
    )
        .into_response()
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(encoded) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
    else {
        return false;
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return false;
    };
    let Ok(decoded) = String::from_utf8(decoded) else {
        return false;
    };
    let password = decoded.split_once(':').map_or("", |(_, p)| p);
    // Compare digests so the comparison time doesn't depend on where the strings differ.
    Sha256::digest(password.as_bytes()) == Sha256::digest(expected.as_bytes())
}

struct Row {
    business: String,
    date: NaiveDate,
    start: String,
    end: String,
    court: String,
    customer: String,
    phone: String,
    price: i64,
}

/// `business`: Some = only that business; None = all of them.
async fn load(st: &AppState, business: Option<Uuid>) -> anyhow::Result<Vec<Row>> {
    let rows: Vec<(String, NaiveDate, String, String, String, String, String, i64)> =
        sqlx::query_as(
            "select b.name,
                    (lower(k.slot) at time zone b.timezone)::date,
                    to_char(lower(k.slot) at time zone b.timezone, 'HH24:MI'),
                    to_char(upper(k.slot) at time zone b.timezone, 'HH24:MI'),
                    c.name, k.customer_name, k.customer_phone,
                    (c.price_per_hour * extract(epoch from upper(k.slot) - lower(k.slot)) / 3600)::bigint
             from bookings k
             join courts c on c.id = k.court_id
             join businesses b on b.id = k.business_id
             where k.status = 'confirmed'
               and ($1::uuid is null or b.id = $1)
               and (lower(k.slot) at time zone b.timezone)::date >= (now() at time zone b.timezone)::date
             order by b.name, lower(k.slot), c.name
             limit 500",
        )
        .bind(business)
        .fetch_all(&st.db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(business, date, start, end, court, customer, phone, price)| Row {
            business,
            date,
            start,
            end,
            court,
            customer,
            phone,
            price,
        })
        .collect())
}

/// `business_name`: Some = single-business page (no per-business headings).
fn render(rows: &[Row], business_name: Option<&str>) -> String {
    let mut body = String::new();
    let mut last: Option<(&str, NaiveDate)> = None;
    for r in rows {
        if last.map(|(b, _)| b) != Some(r.business.as_str()) {
            if last.is_some() {
                body.push_str("</tbody></table>");
            }
            if business_name.is_none() {
                body.push_str(&format!("<h2>{}</h2>", esc(&r.business)));
            }
            body.push_str(
                "<table><thead><tr><th>Hora</th><th>Cancha</th><th>Cliente</th>\
                 <th>Teléfono</th><th>Valor</th></tr></thead><tbody>",
            );
            // New business section: force a day header on its first row.
            last = Some((r.business.as_str(), NaiveDate::MIN));
        }
        if last.map(|(_, d)| d) != Some(r.date) {
            body.push_str(&format!(r#"<tr class="day"><td colspan="5">{}</td></tr>"#, day_label(r.date)));
        }
        body.push_str(&format!(
            r#"<tr class="booking"><td>{} – {}</td><td>{}</td><td>{}</td><td><a href="https://wa.me/{}">{}</a></td><td>{}</td></tr>"#,
            esc(&r.start),
            esc(&r.end),
            esc(&r.court),
            esc(&r.customer),
            esc(&r.phone),
            esc(&r.phone),
            money(r.price),
        ));
        last = Some((r.business.as_str(), r.date));
    }
    if rows.is_empty() {
        body.push_str("<p>No hay reservas desde hoy en adelante.</p>");
    } else {
        body.push_str("</tbody></table>");
    }

    format!(
        r#"<!doctype html>
<html lang="es">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="refresh" content="60">
<meta name="referrer" content="no-referrer">
<meta name="robots" content="noindex, nofollow">
<title>{title}</title>
<style>
  body {{ font-family: system-ui, sans-serif; margin: 1rem; color: #222; }}
  h1 {{ font-size: 1.3rem; margin: 0 0 .25rem; }}
  .sub {{ color: #666; font-size: .85rem; margin-bottom: 1rem; }}
  h2 {{ font-size: 1.1rem; margin: 1.5rem 0 .5rem; }}
  table {{ border-collapse: collapse; width: 100%; max-width: 900px; }}
  th, td {{ text-align: left; padding: .45rem .6rem; border-bottom: 1px solid #e5e5e5; }}
  th {{ font-size: .8rem; color: #666; font-weight: 600; }}
  tr.day td {{ background: #f3f6f3; font-weight: 600; padding-top: .7rem; text-align: left; }}
  td:last-child, th:last-child {{ text-align: right; white-space: nowrap; }}
  a {{ color: #0b7a3e; text-decoration: none; }}
  @media (prefers-color-scheme: dark) {{
    body {{ background: #111; color: #eee; }}
    th, .sub {{ color: #aaa; }} th, td {{ border-color: #333; }}
    tr.day td {{ background: #1d261f; }} a {{ color: #5fd38d; }}
  }}
  td:first-child {{ white-space: nowrap; }}
  /* Phones: each booking becomes a small card (time + value, then court, then customer). */
  @media (max-width: 600px) {{
    thead {{ display: none; }}
    table, tbody, tr, td {{ display: block; }}
    tr.booking {{ display: grid; grid-template-columns: 1fr auto; padding: .55rem .2rem;
                 border-bottom: 1px solid rgba(128, 128, 128, .3); }}
    tr.booking td {{ border: 0; padding: .1rem .4rem; }}
    tr.booking td:nth-child(1) {{ font-weight: 600; }}
    tr.booking td:nth-child(5) {{ grid-column: 2; grid-row: 1; font-weight: 600; }}
    tr.booking td:nth-child(2) {{ grid-column: 1 / -1; }}
    tr.booking td:nth-child(4) {{ text-align: right; }}
    tr.day td {{ padding: .5rem .6rem; }}
  }}
</style>
</head>
<body>
<h1>{title}</h1>
<div class="sub">Desde hoy en adelante · se actualiza cada minuto · {count} reserva(s)</div>
{body}
</body>
</html>"#,
        count = rows.len(),
        title = match business_name {
            Some(n) => format!("Reservas · {}", esc(n)),
            None => "Reservas confirmadas".to_string(),
        },
    )
}

fn day_label(d: NaiveDate) -> String {
    const DAYS: [&str; 7] = ["Lunes", "Martes", "Miércoles", "Jueves", "Viernes", "Sábado", "Domingo"];
    const MONTHS: [&str; 12] = [
        "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
    ];
    format!(
        "{} {} {}",
        DAYS[d.weekday().num_days_from_monday() as usize],
        d.day(),
        MONTHS[d.month0() as usize]
    )
}

/// 70000 -> "$70.000"
fn money(n: i64) -> String {
    let digits = n.abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    format!("{}${out}", if n < 0 { "-" } else { "" })
}

/// Customer names come from WhatsApp: escape them so they can't inject HTML.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_money_and_escapes() {
        assert_eq!(money(70000), "$70.000");
        assert_eq!(money(100000), "$100.000");
        assert_eq!(money(500), "$500");
        assert_eq!(esc(r#"<script>"x"</script>"#), "&lt;script&gt;&quot;x&quot;&lt;/script&gt;");
    }

    #[test]
    fn checks_basic_auth() {
        let mut h = HeaderMap::new();
        assert!(!authorized(&h, "correct-horse-battery"));
        let ok = base64::engine::general_purpose::STANDARD.encode("admin:correct-horse-battery");
        h.insert(header::AUTHORIZATION, format!("Basic {ok}").parse().unwrap());
        assert!(authorized(&h, "correct-horse-battery"));
        let bad = base64::engine::general_purpose::STANDARD.encode("admin:wrong");
        h.insert(header::AUTHORIZATION, format!("Basic {bad}").parse().unwrap());
        assert!(!authorized(&h, "correct-horse-battery"));
    }
}
