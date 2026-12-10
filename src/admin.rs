//! Bookings pages, live from the database: a compact week grid (columns = days, rows = hours,
//! one name badge per booking) plus the list of the selected day's bookings.
//! `?date=YYYY-MM-DD` selects the day (default: today); the grid shows that day's week.
//! - `/admin/{token}`: one business only, via its private link (`businesses.admin_token`).
//!   For the business owner.
//! - `/admin`: every business, behind HTTP Basic auth (any username, password =
//!   ADMIN_PASSWORD). For the operator; the route only answers when ADMIN_PASSWORD is set.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use base64::Engine;
use chrono::{Datelike, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;

pub const MIN_PASSWORD_LEN: usize = 12;

#[derive(Deserialize)]
pub struct DayQuery {
    date: Option<String>,
}

pub async fn bookings_page(
    State(st): State<AppState>,
    Query(q): Query<DayQuery>,
    headers: HeaderMap,
) -> Response {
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
    respond(&st, None, q.date.as_deref()).await
}

/// One business's bookings, via its private link.
pub async fn business_page(
    State(st): State<AppState>,
    Path(token): Path<String>,
    Query(q): Query<DayQuery>,
) -> Response {
    // Tokens are 48 hex chars; anything else is not worth a database query.
    if token.len() != 48 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let id: Option<Uuid> = match sqlx::query_scalar("select id from businesses where admin_token = $1")
        .bind(&token)
        .fetch_optional(&st.db)
        .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("business page: {e:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Error").into_response();
        }
    };
    match id {
        Some(id) => respond(&st, Some(id), q.date.as_deref()).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn respond(st: &AppState, business: Option<Uuid>, date: Option<&str>) -> Response {
    match build(st, business, date).await {
        Ok(html) => page(html),
        Err(e) => {
            tracing::error!("bookings page: {e:#}");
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

// ---------- data ----------

#[derive(sqlx::FromRow)]
struct Business {
    id: Uuid,
    name: String,
    timezone: String,
    opening_time: NaiveTime,
    closing_time: NaiveTime,
}

struct Booking {
    date: NaiveDate,
    start: NaiveTime,
    end: NaiveTime,
    court: String,
    court_type: String,
    customer: String,
    phone: String,
}

/// Everything the page needs about "now", in the business's timezone.
struct Clock {
    today: NaiveDate,
    hour: u32,
    time: NaiveTime,
}

/// `business`: Some = only that business; None = all of them.
async fn build(st: &AppState, business: Option<Uuid>, date: Option<&str>) -> anyhow::Result<String> {
    let businesses: Vec<Business> = sqlx::query_as(
        "select id, name, timezone, opening_time, closing_time
         from businesses where ($1::uuid is null or id = $1) order by name",
    )
    .bind(business)
    .fetch_all(&st.db)
    .await?;

    let tz: chrono_tz::Tz = businesses
        .first()
        .and_then(|b| b.timezone.parse().ok())
        .unwrap_or(chrono_tz::America::Bogota);
    let now = Utc::now().with_timezone(&tz);
    let clock = Clock {
        today: now.date_naive(),
        hour: now.hour(),
        time: now.time(),
    };
    let selected = date
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .unwrap_or(clock.today);
    let monday = week_start(selected);
    let sunday = monday + Duration::days(6);

    let mut sections = String::new();
    for b in &businesses {
        let types: Vec<String> = sqlx::query_scalar(
            "select distinct court_type from courts where business_id = $1 order by court_type",
        )
        .bind(b.id)
        .fetch_all(&st.db)
        .await?;
        let bookings: Vec<Booking> =
            sqlx::query_as::<_, (NaiveDate, NaiveTime, NaiveTime, String, String, String, String)>(
                "select (lower(k.slot) at time zone $4)::date,
                        (lower(k.slot) at time zone $4)::time,
                        (upper(k.slot) at time zone $4)::time,
                        c.name, c.court_type, k.customer_name, k.customer_phone
                 from bookings k join courts c on c.id = k.court_id
                 where k.business_id = $1 and k.status = 'confirmed'
                   and (lower(k.slot) at time zone $4)::date between $2 and $3
                 order by lower(k.slot), c.name",
            )
            .bind(b.id)
            .bind(monday)
            .bind(sunday)
            .bind(&b.timezone)
            .fetch_all(&st.db)
            .await?
            .into_iter()
            .map(|(date, start, end, court, court_type, customer, phone)| Booking {
                date,
                start,
                end,
                court,
                court_type,
                customer,
                phone,
            })
            .collect();

        if business.is_none() {
            sections.push_str(&format!(r#"<h2 class="biz">{}</h2>"#, esc(&b.name)));
        }
        sections.push_str(r#"<div class="layout">"#);
        sections.push_str(&render_week(b, monday, selected, &clock, &types, &bookings));
        sections.push_str(&render_day_panel(selected, &clock, &types, &bookings));
        sections.push_str("</div>");
    }

    let brand = match (business, businesses.first()) {
        (Some(_), Some(b)) => esc(&b.name),
        _ => "Todas las canchas".to_string(),
    };
    Ok(render_page(&brand, selected, monday, &clock, &sections))
}

// ---------- rendering ----------

const DAYS: [&str; 7] = ["Lunes", "Martes", "Miércoles", "Jueves", "Viernes", "Sábado", "Domingo"];
const DAYS_SHORT: [&str; 7] = ["Lun", "Mar", "Mié", "Jue", "Vie", "Sáb", "Dom"];
const MONTHS: [&str; 12] = [
    "enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto", "septiembre",
    "octubre", "noviembre", "diciembre",
];

fn week_start(d: NaiveDate) -> NaiveDate {
    d - Duration::days(d.weekday().num_days_from_monday() as i64)
}

fn type_label(t: &str) -> String {
    match t {
        "futbol5" => "Fútbol 5".into(),
        "futbol7" => "Fútbol 7".into(),
        "futbol8" => "Fútbol 8".into(),
        "futbol11" => "Fútbol 11".into(),
        "volley" | "voley" | "voleibol" => "Volley".into(),
        "padel" => "Pádel".into(),
        "tenis" => "Tenis".into(),
        other => other.to_string(),
    }
}

/// Line icon (one set, 1.5 stroke, current text color) for a court type. Football variants
/// share the ball, with the team size next to it so 5 and 7 can be told apart.
fn type_icon(t: &str) -> String {
    const BALL: &str = r#"<circle cx="12" cy="12" r="9"/><path d="M12 8l3.3 2.4-1.3 3.9H10l-1.3-3.9z"/><path d="M12 3v5M15.3 10.4l4.6-1.6M14 14.3l2.8 4.1M10 14.3l-2.8 4.1M8.7 10.4L4.1 8.8"/>"#;
    // lucide "volleyball" (ISC license)
    const VOLLEY: &str = r#"<circle cx="12" cy="12" r="9"/><path d="M11.1 7.1a16.55 16.55 0 0 1 10.9 4"/><path d="M12 12a12.6 12.6 0 0 1-8.7 5"/><path d="M16.8 13.6a16.55 16.55 0 0 1-9 7.5"/><path d="M20.7 17a12.8 12.8 0 0 0-8.7-5 13.3 13.3 0 0 1 0-10"/><path d="M6.3 3.8a16.55 16.55 0 0 0 1.9 11.5"/>"#;
    const RACKET: &str = r#"<circle cx="12" cy="12" r="9"/><path d="M5.6 5.6a9 9 0 0 1 0 12.8M18.4 5.6a9 9 0 0 0 0 12.8"/>"#;
    const COURT: &str = r#"<rect x="3" y="6" width="18" height="12"/><path d="M12 6v12"/><circle cx="12" cy="12" r="2.5"/>"#;
    let (paths, size) = match t {
        "volley" | "voley" | "voleibol" => (VOLLEY, None),
        "padel" | "tenis" => (RACKET, None),
        _ => match t.strip_prefix("futbol") {
            Some(n) => (BALL, Some(n)),
            None => (COURT, None),
        },
    };
    format!(
        r#"<span class="ico"><svg viewBox="0 0 24 24" aria-hidden="true">{paths}</svg>{}</span>"#,
        size.map(|n| format!(r#"<span class="n">{}</span>"#, esc(n))).unwrap_or_default()
    )
}

/// "Fútbol 5 - Cancha 2" -> "Cancha 2"
fn court_short(name: &str) -> &str {
    name.rsplit(" - ").next().unwrap_or(name)
}

fn render_day_panel(day: NaiveDate, clock: &Clock, types: &[String], bookings: &[Booking]) -> String {
    let of_day: Vec<&Booking> = bookings.iter().filter(|b| b.date == day).collect();
    let mut h = String::from(r#"<aside class="panel">"#);
    h.push_str(&format!(
        r#"<div class="panel-head"><span class="pday">{} {}</span><span class="pmonth">de {}</span>{}</div>"#,
        DAYS[day.weekday().num_days_from_monday() as usize],
        day.day(),
        MONTHS[day.month0() as usize],
        match (day - clock.today).num_days() {
            0 => r#"<span class="tag">Hoy</span>"#,
            1 => r#"<span class="tag">Mañana</span>"#,
            _ => "",
        }
    ));
    h.push_str(&format!(
        r#"<div class="psum">{}</div>"#,
        match of_day.len() {
            0 => "Sin reservas".to_string(),
            1 => "1 reserva".to_string(),
            n => format!("{n} reservas"),
        }
    ));
    for t in types {
        let of_type: Vec<&&Booking> = of_day.iter().filter(|b| &b.court_type == t).collect();
        if of_type.is_empty() {
            continue;
        }
        h.push_str(&format!(
            r#"<div class="group"><div class="gtitle">{}<span>{}</span><span class="count">{}</span></div>"#,
            type_icon(t),
            esc(&type_label(t)),
            of_type.len()
        ));
        for b in of_type {
            let done = day < clock.today || (day == clock.today && end_min(b) <= minutes(clock.time));
            h.push_str(&format!(
                r#"<a class="item{}" href="https://wa.me/{phone}"><span class="time">{time}</span><span class="who">{name}</span><span class="court">{court}</span></a>"#,
                if done { " done" } else { "" },
                phone = esc(&b.phone),
                time = time_label(b.start),
                name = esc(&b.customer),
                court = esc(court_short(&b.court)),
            ));
        }
        h.push_str("</div>");
    }
    h.push_str("</aside>");
    h
}

fn render_week(
    b: &Business,
    monday: NaiveDate,
    selected: NaiveDate,
    clock: &Clock,
    types: &[String],
    bookings: &[Booking],
) -> String {
    let first_hour = b.opening_time.hour();
    // Closing at 23:00 -> last row is 22:00; at 23:30 -> last row is 23:00.
    let last_hour = if b.closing_time.minute() > 0 {
        b.closing_time.hour()
    } else {
        b.closing_time.hour().saturating_sub(1)
    }
    .max(first_hour);

    let mut h = String::from(r#"<section class="week"><div class="scroll"><table><thead><tr><th class="corner"></th>"#);
    for i in 0..7 {
        let d = monday + Duration::days(i);
        let mut class = vec![];
        if d == clock.today {
            class.push("today");
        }
        if d == selected {
            class.push("selected");
        }
        h.push_str(&format!(
            r#"<th class="{}"><a href="?date={}"><span class="dow">{}</span><span class="dnum">{}</span></a></th>"#,
            class.join(" "),
            d.format("%Y-%m-%d"),
            DAYS_SHORT[i as usize],
            d.day()
        ));
    }
    h.push_str("</tr></thead><tbody>");

    for hour in first_hour..=last_hour {
        let (row_start, row_end) = (hour * 60, (hour + 1) * 60);
        h.push_str(&format!(r#"<tr><th class="hour">{}</th>"#, hour_label((hour * 60) as i64)));
        for i in 0..7 {
            let d = monday + Duration::days(i);
            let past = d < clock.today || (d == clock.today && hour < clock.hour);
            let now = d == clock.today && hour == clock.hour;
            let mut class = vec![];
            if past {
                class.push("past");
            }
            if d == selected {
                class.push("selected");
            }
            if now {
                class.push("now");
            }
            // Signature: a thin line at the current minute inside today's current hour.
            let style = if now {
                format!(r#" style="--m:{:.0}%""#, clock.time.minute() as f64 / 60.0 * 100.0)
            } else {
                String::new()
            };
            h.push_str(&format!(r#"<td class="{}"{}>"#, class.join(" "), style));
            // One badge per booking that occupies any part of this hour (bookings never cross midnight).
            for bk in bookings
                .iter()
                .filter(|bk| bk.date == d && minutes(bk.start) < row_end && end_min(bk) > row_start)
            {
                h.push_str(&format!(
                    r#"<a class="badge" href="https://wa.me/{}" title="{} · {} · {}–{}">{}<span class="name">{}</span></a>"#,
                    esc(&bk.phone),
                    esc(&bk.customer),
                    esc(&bk.court),
                    time_label(bk.start),
                    time_label(bk.end),
                    type_icon(&bk.court_type),
                    esc(&bk.customer),
                ));
            }
            h.push_str("</td>");
        }
        h.push_str("</tr>");
    }
    h.push_str("</tbody></table></div>");

    h.push_str(r#"<div class="legend">"#);
    for t in types {
        h.push_str(&format!(r#"<span>{}{}</span>"#, type_icon(t), esc(&type_label(t))));
    }
    h.push_str(r#"<span class="hint">Toca una reserva para escribirle al cliente</span></div></section>"#);
    h
}

fn render_page(brand: &str, selected: NaiveDate, monday: NaiveDate, clock: &Clock, sections: &str) -> String {
    let prev = monday - Duration::days(7);
    let next = monday + Duration::days(7);
    let sunday = monday + Duration::days(6);
    let today_link = if selected == clock.today {
        String::new()
    } else {
        r#"<a class="btn text" href="?">Hoy</a>"#.to_string()
    };
    let period = if monday.month() == sunday.month() {
        format!("{} – {} de {}", monday.day(), sunday.day(), MONTHS[sunday.month0() as usize])
    } else {
        format!(
            "{} de {} – {} de {}",
            monday.day(),
            MONTHS[monday.month0() as usize],
            sunday.day(),
            MONTHS[sunday.month0() as usize]
        )
    };
    let chevron = |d: &str| {
        format!(r#"<svg viewBox="0 0 24 24" aria-hidden="true"><path d="{d}"/></svg>"#)
    };
    format!(
        r#"<!doctype html>
<html lang="es">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light only">
<meta http-equiv="refresh" content="60">
<meta name="referrer" content="no-referrer">
<meta name="robots" content="noindex, nofollow">
<title>{period} · {brand}</title>
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=Geist:wght@400;500;600&family=Geist+Mono:wght@400;500&display=swap" rel="stylesheet">
<style>
  /* unslop by @heydamir (CC BY 4.0) guided this redesign. */
  :root {{
    color-scheme: light;
    --bg: #ffffff; --raised: #f4f4f5; --past: #fafafa;
    --line: rgba(23, 23, 23, .08); --line-strong: rgba(23, 23, 23, .14);
    --ink: #171717; --ink-2: #525252; --muted: #737373;
    --accent: #15803d;
    --sans: "Geist", system-ui, -apple-system, sans-serif;
    --mono: "Geist Mono", ui-monospace, SFMono-Regular, Menlo, monospace;
  }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; padding: 32px; background: var(--bg); color: var(--ink);
          font: 400 14px/20px var(--sans); }}
  a {{ color: inherit; text-decoration: none; }}
  svg {{ width: 16px; height: 16px; fill: none; stroke: currentColor; stroke-width: 1.5;
         stroke-linecap: round; stroke-linejoin: round; flex: none; }}

  .top {{ display: flex; align-items: flex-end; justify-content: space-between; gap: 16px;
          flex-wrap: wrap; margin-bottom: 24px; }}
  .brand {{ font-size: 14px; color: var(--muted); margin-bottom: 4px; }}
  h1 {{ margin: 0; font-size: 28px; line-height: 32px; font-weight: 500; }}
  .nav {{ display: flex; gap: 8px; }}
  .btn {{ display: inline-flex; align-items: center; justify-content: center; height: 36px; min-width: 36px;
          padding: 0 8px; border: 1px solid var(--line-strong); background: var(--bg); color: var(--ink-2);
          transition: background-color 150ms cubic-bezier(.22, 1, .36, 1); }}
  .btn.text {{ padding: 0 16px; font-weight: 500; color: var(--ink); }}
  .btn:hover {{ background: var(--raised); }}
  .btn:focus-visible, .badge:focus-visible, .item:focus-visible, thead a:focus-visible {{
    outline: 2px solid var(--accent); outline-offset: 2px; }}
  h2.biz {{ font-size: 16px; font-weight: 500; margin: 32px 0 12px; }}

  .layout {{ display: flex; gap: 24px; align-items: flex-start; }}
  .week {{ flex: 1; min-width: 0; border: 1px solid var(--line-strong); }}
  .scroll {{ overflow-x: auto; }}
  table {{ border-collapse: collapse; width: 100%; table-layout: fixed; }}
  th, td {{ border: 1px solid var(--line); }}
  tr > :first-child {{ border-left: 0; }} tr > :last-child {{ border-right: 0; }}
  thead th {{ border-top: 0; padding: 0; font-weight: 400; }}
  th.corner, th.hour {{ width: 56px; }}
  thead a {{ display: flex; flex-direction: column; align-items: center; gap: 2px; padding: 12px 4px 8px; }}
  .dow {{ font-size: 12px; line-height: 16px; color: var(--muted); }}
  .dnum {{ font-size: 16px; line-height: 20px; font-weight: 500; font-variant-numeric: tabular-nums; }}
  th.today .dnum {{ color: var(--accent); }}
  th.selected, td.selected {{ background: var(--raised); }}
  th.selected .dow {{ color: var(--ink-2); }}
  th.hour {{ font: 400 12px/16px var(--mono); color: var(--muted); text-align: right; padding: 10px 8px 0 0;
             vertical-align: top; white-space: nowrap; }}
  td {{ height: 36px; padding: 4px; vertical-align: top; }}
  td.past {{ background: var(--past); }}
  td.past.selected {{ background: #efeff0; }}
  td.now {{ background-image: linear-gradient(var(--accent), var(--accent));
            background-size: 100% 2px; background-repeat: no-repeat; background-position: 0 var(--m); }}

  .badge {{ display: flex; align-items: center; gap: 4px; height: 24px; margin-bottom: 4px; padding: 0 8px 0 6px;
            border: 1px solid var(--line-strong); border-radius: 999px; background: var(--bg);
            font-size: 12px; font-weight: 500; color: var(--ink); min-width: 0;
            transition: border-color 150ms cubic-bezier(.22, 1, .36, 1); }}
  .badge:last-child {{ margin-bottom: 0; }}
  .badge:hover {{ border-color: var(--ink-2); }}
  .badge .name {{ overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
  td.past .badge {{ opacity: .45; }}
  .ico {{ display: inline-flex; align-items: center; gap: 1px; color: var(--muted); flex: none; }}
  .badge .ico svg {{ width: 14px; height: 14px; }}
  .ico .n {{ font: 500 10px/1 var(--mono); }}

  .legend {{ display: flex; flex-wrap: wrap; align-items: center; gap: 8px 20px; padding: 12px 16px;
             border-top: 1px solid var(--line-strong); font-size: 12px; color: var(--ink-2); }}
  .legend > span {{ display: inline-flex; align-items: center; gap: 8px; }}
  .legend .hint {{ margin-left: auto; color: var(--muted); }}

  .panel {{ width: 288px; flex: none; border: 1px solid var(--line-strong); padding: 20px; }}
  .panel-head {{ display: flex; align-items: baseline; gap: 6px; flex-wrap: wrap; }}
  .pday {{ font-size: 20px; line-height: 28px; font-weight: 500; }}
  .pmonth {{ font-size: 14px; color: var(--muted); }}
  .tag {{ margin-left: auto; font-size: 12px; line-height: 16px; font-weight: 500; color: var(--accent); }}
  .psum {{ font: 400 12px/16px var(--mono); color: var(--muted); margin: 4px 0 20px; }}
  .group + .group {{ margin-top: 20px; }}
  .gtitle {{ display: flex; align-items: center; gap: 8px; font-size: 13px; font-weight: 500; color: var(--ink-2);
             padding-bottom: 8px; border-bottom: 1px solid var(--line-strong); }}
  .gtitle .count {{ margin-left: auto; font: 400 12px var(--mono); color: var(--muted); }}
  .item {{ display: grid; grid-template-columns: 64px 1fr auto; align-items: center; gap: 8px; height: 36px;
           border-bottom: 1px solid var(--line); transition: background-color 150ms cubic-bezier(.22, 1, .36, 1); }}
  .item:hover {{ background: var(--raised); }}
  .item .time {{ font: 400 12px var(--mono); color: var(--ink-2); font-variant-numeric: tabular-nums; }}
  .item .who {{ font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
  .item .court {{ font-size: 12px; color: var(--muted); }}
  .item.done {{ opacity: .5; }}

  @media (max-width: 760px) {{
    body {{ padding: 16px; }}
    h1 {{ font-size: 22px; line-height: 28px; }}
    .top {{ margin-bottom: 16px; }}
    .layout {{ flex-direction: column; gap: 16px; }}
    .panel {{ order: -1; width: 100%; padding: 16px; }}
    .week {{ width: 100%; }}
    table {{ min-width: 820px; }}
    th.corner, th.hour {{ width: 48px; position: sticky; left: 0; background: var(--bg); z-index: 1; }}
    .legend .hint {{ margin-left: 0; width: 100%; }}
  }}
</style>
</head>
<body>
<header class="top">
  <div>
    <div class="brand">{brand}</div>
    <h1>{period}</h1>
  </div>
  <nav class="nav">
    <a class="btn" href="?date={prev}" aria-label="Semana anterior">{chev_l}</a>
    <a class="btn" href="?date={next}" aria-label="Semana siguiente">{chev_r}</a>
    {today_link}
  </nav>
</header>
{sections}
<script>
  // On a phone the week scrolls sideways: start with the selected day in view.
  document.querySelectorAll('.scroll').forEach(s => {{
    const th = s.querySelector('th.selected');
    if (th) s.scrollLeft = th.offsetLeft - s.clientWidth / 2 + th.offsetWidth / 2;
  }});
</script>
</body>
</html>"#,
        prev = prev.format("%Y-%m-%d"),
        next = next.format("%Y-%m-%d"),
        chev_l = chevron("M15 18l-6-6 6-6"),
        chev_r = chevron("M9 18l6-6-6-6"),
    )
}

/// Minutes since midnight.
fn minutes(t: NaiveTime) -> u32 {
    t.hour() * 60 + t.minute()
}

/// End of a booking in minutes since its day's midnight: a booking ending at 00:00 ends at
/// 24:00 of its own day (bookings never cross midnight), not at the start of it.
fn end_min(b: &Booking) -> u32 {
    match minutes(b.end) {
        0 => 24 * 60,
        m => m,
    }
}

/// 1140 (minutes) -> "7 pm"
fn hour_label(min: i64) -> String {
    let h = (min / 60) % 24;
    let (h12, suffix) = match h {
        0 => (12, "am"),
        1..=11 => (h, "am"),
        12 => (12, "pm"),
        _ => (h - 12, "pm"),
    };
    format!("{h12} {suffix}")
}

/// 19:00 -> "7:00 pm"
fn time_label(t: NaiveTime) -> String {
    let h = t.hour() % 12;
    format!(
        "{}:{:02} {}",
        if h == 0 { 12 } else { h },
        t.minute(),
        if t.hour() < 12 { "am" } else { "pm" }
    )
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

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn date(d: &str) -> NaiveDate {
        NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap()
    }

    /// Wednesday 9 Dec 2026, 10:30 — the week runs Mon 7 to Sun 13.
    fn clock() -> Clock {
        Clock { today: date("2026-12-09"), hour: 10, time: t(10, 30) }
    }

    fn business(open: NaiveTime, close: NaiveTime) -> Business {
        Business {
            id: Uuid::nil(),
            name: "Tercer Tiempo".into(),
            timezone: "America/Bogota".into(),
            opening_time: open,
            closing_time: close,
        }
    }

    fn bk(day: &str, start: NaiveTime, end: NaiveTime, court: &str, ty: &str, who: &str) -> Booking {
        Booking {
            date: date(day),
            start,
            end,
            court: court.into(),
            court_type: ty.into(),
            customer: who.into(),
            phone: "573001112233".into(),
        }
    }

    fn types() -> Vec<String> {
        vec!["futbol5".into(), "futbol7".into(), "volley".into()]
    }

    fn week(bookings: &[Booking]) -> String {
        let b = business(t(8, 0), t(23, 0));
        let c = clock();
        render_week(&b, week_start(c.today), c.today, &c, &types(), bookings)
    }

    /// The `<td>` of the row labelled `hour` ("7 pm") for `day` (0 = Monday), from its class to `</td>`.
    fn cell(html: &str, hour: &str, day: usize) -> String {
        let row = html
            .split("<tr>")
            .find(|r| r.starts_with(&format!(r#"<th class="hour">{hour}</th>"#)))
            .unwrap_or_else(|| panic!("no row {hour}"));
        row.split("<td").nth(day + 1).unwrap().split("</td>").next().unwrap().to_string()
    }

    fn hour_rows(html: &str) -> Vec<String> {
        html.split(r#"<th class="hour">"#)
            .skip(1)
            .map(|r| r.split("</th>").next().unwrap().to_string())
            .collect()
    }

    // ---------- labels and helpers ----------

    #[test]
    fn formats_labels_and_escapes() {
        assert_eq!(hour_label(19 * 60), "7 pm");
        assert_eq!(hour_label(12 * 60), "12 pm");
        assert_eq!(hour_label(0), "12 am");
        assert_eq!(hour_label(8 * 60), "8 am");
        assert_eq!(time_label(t(19, 30)), "7:30 pm");
        assert_eq!(time_label(t(0, 0)), "12:00 am");
        assert_eq!(time_label(t(12, 5)), "12:05 pm");
        assert_eq!(type_label("futbol5"), "Fútbol 5");
        assert_eq!(type_label("voleibol"), "Volley");
        assert_eq!(type_label("squash"), "squash");
        assert_eq!(court_short("Fútbol 5 - Cancha 2"), "Cancha 2");
        assert_eq!(court_short("Principal"), "Principal");
        assert_eq!(esc(r#"<script>"x"</script>"#), "&lt;script&gt;&quot;x&quot;&lt;/script&gt;");
        assert_eq!(esc("O'Neil & Co"), "O&#39;Neil &amp; Co");
    }

    #[test]
    fn icons_tell_court_types_apart() {
        assert!(type_icon("futbol7").contains(r#"<span class="n">7</span>"#));
        assert!(type_icon("futbol5").contains(r#"<span class="n">5</span>"#));
        let volley = type_icon("volley");
        assert!(!volley.contains(r#"class="n""#));
        assert_ne!(volley, type_icon("padel"));
        assert_ne!(volley, type_icon("squash"));
        // Every icon is a line icon that follows the text color, hidden from screen readers.
        for ty in ["futbol5", "volley", "padel", "squash"] {
            assert!(type_icon(ty).contains(r#"aria-hidden="true""#), "{ty}");
        }
    }

    #[test]
    fn weeks_start_on_monday() {
        assert_eq!(week_start(date("2026-12-09")), date("2026-12-07"));
        assert_eq!(week_start(date("2026-12-07")), date("2026-12-07"));
        assert_eq!(week_start(date("2026-12-13")), date("2026-12-07"));
        // Across a month and a year.
        assert_eq!(week_start(date("2027-01-01")), date("2026-12-28"));
    }

    #[test]
    fn midnight_is_the_end_of_the_day() {
        let b = bk("2026-12-09", t(23, 0), t(0, 0), "C", "futbol5", "X");
        assert_eq!(end_min(&b), 24 * 60);
        let b = bk("2026-12-09", t(18, 0), t(19, 30), "C", "futbol5", "X");
        assert_eq!(end_min(&b), 19 * 60 + 30);
    }

    // ---------- auth ----------

    fn basic(user_pass: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        let v = base64::engine::general_purpose::STANDARD.encode(user_pass);
        h.insert(header::AUTHORIZATION, format!("Basic {v}").parse().unwrap());
        h
    }

    #[test]
    fn checks_basic_auth() {
        let pass = "correct-horse-battery";
        assert!(!authorized(&HeaderMap::new(), pass));
        assert!(authorized(&basic("admin:correct-horse-battery"), pass));
        // Any username works; only the password matters.
        assert!(authorized(&basic(":correct-horse-battery"), pass));
        assert!(authorized(&basic("otro:correct-horse-battery"), pass));
        // Passwords may contain ':'.
        assert!(authorized(&basic("admin:a:b:c-long-enough"), "a:b:c-long-enough"));
        assert!(!authorized(&basic("admin:wrong"), pass));
        assert!(!authorized(&basic("admin:"), pass));
        assert!(!authorized(&basic("correct-horse-battery"), pass)); // no ':' at all
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, "Basic not-base64!!".parse().unwrap());
        assert!(!authorized(&h, pass));
        h.insert(header::AUTHORIZATION, "Bearer correct-horse-battery".parse().unwrap());
        assert!(!authorized(&h, pass));
    }

    // ---------- week grid ----------

    #[test]
    fn week_has_one_row_per_opening_hour() {
        let c = clock();
        let (mon, sel) = (week_start(c.today), c.today);
        let rows = |open, close| hour_rows(&render_week(&business(open, close), mon, sel, &c, &[], &[]));
        let r = rows(t(8, 0), t(23, 0));
        assert_eq!(r.first().unwrap(), "8 am");
        assert_eq!(r.last().unwrap(), "10 pm");
        assert_eq!(r.len(), 15);
        // Closing at 23:30 needs an 11 pm row.
        assert_eq!(rows(t(8, 0), t(23, 30)).last().unwrap(), "11 pm");
        // Opening and closing in the same hour still shows that hour.
        assert_eq!(rows(t(9, 0), t(9, 0)), vec!["9 am"]);
    }

    #[test]
    fn header_marks_today_and_selected_day() {
        let c = clock();
        let b = business(t(8, 0), t(23, 0));
        let html = render_week(&b, date("2026-12-07"), date("2026-12-11"), &c, &[], &[]);
        let head = html.split("</thead>").next().unwrap();
        assert!(head.contains(r#"<th class="today"><a href="?date=2026-12-09"><span class="dow">Mié</span><span class="dnum">9</span>"#));
        assert!(head.contains(r#"<th class="selected"><a href="?date=2026-12-11"><span class="dow">Vie</span>"#));
        assert!(head.contains(r#"<a href="?date=2026-12-07"><span class="dow">Lun</span>"#));
        assert!(head.contains(r#"<a href="?date=2026-12-13"><span class="dow">Dom</span>"#));
        // Today selected: both classes on the same column.
        let html = render_week(&b, date("2026-12-07"), c.today, &c, &[], &[]);
        assert!(html.contains(r#"<th class="today selected"><a href="?date=2026-12-09">"#));
    }

    #[test]
    fn bookings_land_on_their_day_and_hour() {
        let html = week(&[bk("2026-12-11", t(19, 0), t(20, 0), "Fútbol 5 - Cancha 1", "futbol5", "Los Pibes FC")]);
        assert!(cell(&html, "7 pm", 4).contains("Los Pibes FC"));
        assert_eq!(html.matches(r#"class="badge""#).count(), 1);
        for (hour, day) in [("6 pm", 4), ("8 pm", 4), ("7 pm", 3), ("7 pm", 5)] {
            assert!(!cell(&html, hour, day).contains("badge"), "{hour} day {day}");
        }
    }

    #[test]
    fn badge_links_to_the_customer_and_shows_details() {
        let html = week(&[bk("2026-12-11", t(19, 30), t(20, 30), "Fútbol 7 - Cancha 2", "futbol7", "Ana")]);
        let c = cell(&html, "7 pm", 4);
        assert!(c.contains(r#"href="https://wa.me/573001112233""#));
        assert!(c.contains(r#"title="Ana · Fútbol 7 - Cancha 2 · 7:30 pm–8:30 pm""#));
        assert!(c.contains(r#"<span class="n">7</span>"#));
        assert!(c.contains(r#"<span class="name">Ana</span>"#));
    }

    #[test]
    fn same_hour_bookings_stack_in_one_cell() {
        let html = week(&[
            bk("2026-12-11", t(18, 0), t(19, 0), "Fútbol 5 - Cancha 1", "futbol5", "Santiago"),
            bk("2026-12-11", t(18, 0), t(19, 0), "Fútbol 5 - Cancha 2", "futbol5", "Real Amigos"),
            bk("2026-12-11", t(18, 0), t(19, 0), "Volley - Cancha 1", "volley", "Mariana"),
        ]);
        let c = cell(&html, "6 pm", 4);
        assert_eq!(c.matches(r#"class="badge""#).count(), 3);
        // In the given order (the query sorts by start time, then court).
        let (a, b, m) = (c.find("Santiago").unwrap(), c.find("Real Amigos").unwrap(), c.find("Mariana").unwrap());
        assert!(a < b && b < m);
    }

    #[test]
    fn long_bookings_show_in_every_hour_they_cover() {
        // 19:00–20:30 covers the 7 pm and 8 pm rows, not 9 pm.
        let html = week(&[bk("2026-12-11", t(19, 0), t(20, 30), "C", "futbol7", "Deportivo")]);
        assert!(cell(&html, "7 pm", 4).contains("Deportivo"));
        assert!(cell(&html, "8 pm", 4).contains("Deportivo"));
        assert!(!cell(&html, "9 pm", 4).contains("Deportivo"));
        // 18:30–19:30 starts mid-hour: 6 pm and 7 pm.
        let html = week(&[bk("2026-12-11", t(18, 30), t(19, 30), "C", "futbol7", "Mitad")]);
        assert!(cell(&html, "6 pm", 4).contains("Mitad"));
        assert!(cell(&html, "7 pm", 4).contains("Mitad"));
        // Ending exactly on the hour doesn't spill into the next row.
        let html = week(&[bk("2026-12-11", t(17, 0), t(18, 0), "C", "futbol7", "Justo")]);
        assert!(!cell(&html, "6 pm", 4).contains("Justo"));
    }

    #[test]
    fn bookings_ending_at_midnight_show_up() {
        let b = business(t(8, 0), t(23, 59));
        let c = clock();
        let html = render_week(
            &b,
            week_start(c.today),
            c.today,
            &c,
            &[],
            &[
                bk("2026-12-11", t(22, 0), t(0, 0), "C", "futbol5", "Dos Horas"),
                bk("2026-12-11", t(23, 0), t(0, 0), "C", "futbol5", "Ultima"),
            ],
        );
        assert!(cell(&html, "10 pm", 4).contains("Dos Horas"));
        assert!(cell(&html, "11 pm", 4).contains("Dos Horas"));
        assert!(cell(&html, "11 pm", 4).contains("Ultima"));
        assert!(!cell(&html, "10 pm", 4).contains("Ultima"));
        // Not on the next morning.
        assert!(!cell(&html, "8 am", 5).contains("badge"));
    }

    #[test]
    fn past_hours_are_dimmed_and_now_has_the_line() {
        let html = week(&[]);
        // Monday and Tuesday are over.
        assert!(cell(&html, "10 pm", 0).starts_with(r#" class="past""#));
        assert!(cell(&html, "8 am", 1).starts_with(r#" class="past""#));
        // Today (selected): before 10 am is past, 10 am is now, later is ahead.
        assert!(cell(&html, "9 am", 2).starts_with(r#" class="past selected""#));
        assert!(cell(&html, "10 am", 2).starts_with(r#" class="selected now" style="--m:50%""#));
        assert!(cell(&html, "11 am", 2).starts_with(r#" class="selected""#));
        // Thursday is ahead.
        assert!(cell(&html, "8 am", 3).starts_with(r#" class="""#));
        // Only one cell carries the current-time line.
        assert_eq!(html.matches("--m:").count(), 1);
    }

    #[test]
    fn other_weeks_have_no_today_and_no_line() {
        let c = clock();
        let b = business(t(8, 0), t(23, 0));
        let html = render_week(&b, date("2026-12-14"), date("2026-12-14"), &c, &[], &[]);
        assert!(!html.contains("today"));
        assert!(!html.contains("--m:"));
        assert!(!html.contains("past"));
        let html = render_week(&b, date("2026-11-30"), date("2026-11-30"), &c, &[], &[]);
        assert_eq!(html.matches(r#"<td class="past"#).count(), 7 * 15);
    }

    #[test]
    fn customer_names_are_escaped() {
        let evil = r#"<img src=x onerror="alert(1)">"#;
        let html = week(&[bk("2026-12-11", t(19, 0), t(20, 0), "C", "futbol5", evil)]);
        assert!(!html.contains("<img"));
        assert!(html.contains("&lt;img src=x onerror=&quot;alert(1)&quot;&gt;"));
        let c = clock();
        let panel = render_day_panel(date("2026-12-11"), &c, &types(), &[bk("2026-12-11", t(19, 0), t(20, 0), "C", "futbol5", evil)]);
        assert!(!panel.contains("<img"));
    }

    #[test]
    fn legend_lists_the_court_types() {
        let html = week(&[]);
        let legend = html.split(r#"<div class="legend">"#).nth(1).unwrap();
        let (f5, f7, v) = (legend.find("Fútbol 5").unwrap(), legend.find("Fútbol 7").unwrap(), legend.find("Volley").unwrap());
        assert!(f5 < f7 && f7 < v);
        assert!(legend.contains("Toca una reserva para escribirle al cliente"));
    }

    // ---------- day panel ----------

    #[test]
    fn panel_groups_the_day_by_court_type() {
        let c = clock();
        let day = date("2026-12-11");
        let panel = render_day_panel(
            day,
            &c,
            &types(),
            &[
                bk("2026-12-11", t(10, 0), t(11, 0), "Fútbol 5 - Cancha 1", "futbol5", "Juan"),
                bk("2026-12-11", t(18, 0), t(19, 0), "Fútbol 5 - Cancha 2", "futbol5", "Real Amigos"),
                bk("2026-12-11", t(19, 0), t(20, 0), "Volley - Cancha 3", "volley", "Mariana"),
                bk("2026-12-12", t(19, 0), t(20, 0), "Fútbol 7 - Cancha 1", "futbol7", "Otro Dia"),
            ],
        );
        assert!(panel.contains(r#"<span class="pday">Viernes 11</span><span class="pmonth">de diciembre</span>"#));
        assert!(panel.contains(r#"<div class="psum">3 reservas</div>"#));
        assert!(!panel.contains("Otro Dia"));
        // No group for a type without bookings that day.
        assert!(!panel.contains("Fútbol 7"));
        assert!(panel.contains(r#"<span>Fútbol 5</span><span class="count">2</span>"#));
        assert!(panel.contains(r#"<span>Volley</span><span class="count">1</span>"#));
        assert!(panel.contains(
            r#"<a class="item" href="https://wa.me/573001112233"><span class="time">6:00 pm</span><span class="who">Real Amigos</span><span class="court">Cancha 2</span></a>"#
        ));
        // Groups follow the type order; items keep their time order.
        assert!(panel.find("Juan").unwrap() < panel.find("Real Amigos").unwrap());
        assert!(panel.find("Real Amigos").unwrap() < panel.find("Mariana").unwrap());
    }

    #[test]
    fn panel_counts_and_tags_days() {
        let c = clock();
        let one = [bk("2026-12-09", t(19, 0), t(20, 0), "C", "futbol5", "A")];
        let p = |d: &str, b: &[Booking]| render_day_panel(date(d), &c, &types(), b);
        assert!(p("2026-12-09", &one).contains(r#"<div class="psum">1 reserva</div>"#));
        assert!(p("2026-12-09", &one).contains(r#"<span class="tag">Hoy</span>"#));
        assert!(p("2026-12-10", &[]).contains(r#"<span class="tag">Mañana</span>"#));
        assert!(p("2026-12-10", &[]).contains(r#"<div class="psum">Sin reservas</div>"#));
        assert!(!p("2026-12-08", &[]).contains(r#"class="tag""#));
        assert!(!p("2026-12-12", &[]).contains(r#"class="tag""#));
        assert!(p("2026-12-13", &[]).contains("Domingo 13"));
        assert!(p("2026-12-07", &[]).contains("Lunes 7"));
    }

    #[test]
    fn panel_dims_finished_bookings() {
        let c = clock(); // 10:30 on the 9th
        let items = |d: &str, b: Booking| render_day_panel(date(d), &c, &types(), &[b]);
        // Finished earlier today.
        assert!(items("2026-12-09", bk("2026-12-09", t(8, 0), t(9, 0), "C", "futbol5", "A")).contains(r#"class="item done""#));
        // Ends exactly now: finished.
        assert!(items("2026-12-09", bk("2026-12-09", t(9, 30), t(10, 30), "C", "futbol5", "A")).contains(r#"class="item done""#));
        // In progress or later today: not finished.
        assert!(items("2026-12-09", bk("2026-12-09", t(10, 0), t(11, 0), "C", "futbol5", "A")).contains(r#"class="item""#));
        assert!(items("2026-12-09", bk("2026-12-09", t(23, 0), t(0, 0), "C", "futbol5", "A")).contains(r#"class="item""#));
        // Any booking on a past day is finished, any on a future day is not.
        assert!(items("2026-12-08", bk("2026-12-08", t(23, 0), t(0, 0), "C", "futbol5", "A")).contains(r#"class="item done""#));
        assert!(items("2026-12-10", bk("2026-12-10", t(8, 0), t(9, 0), "C", "futbol5", "A")).contains(r#"class="item""#));
    }

    // ---------- page ----------

    #[test]
    fn page_title_and_week_navigation() {
        let c = clock();
        let html = render_page("Tercer Tiempo", c.today, date("2026-12-07"), &c, "");
        assert!(html.contains("<h1>7 – 13 de diciembre</h1>"));
        assert!(html.contains(r#"<div class="brand">Tercer Tiempo</div>"#));
        assert!(html.contains("<title>7 – 13 de diciembre · Tercer Tiempo</title>"));
        assert!(html.contains(r#"href="?date=2026-11-30" aria-label="Semana anterior""#));
        assert!(html.contains(r#"href="?date=2026-12-14" aria-label="Semana siguiente""#));
        // Already on today: no "Hoy" button.
        assert!(!html.contains(r#"class="btn text""#));
        let html = render_page("Tercer Tiempo", date("2026-12-16"), date("2026-12-14"), &c, "");
        assert!(html.contains(r#"<a class="btn text" href="?">Hoy</a>"#));
    }

    #[test]
    fn page_title_across_months() {
        let c = clock();
        let html = render_page("X", date("2026-12-30"), date("2026-12-28"), &c, "");
        assert!(html.contains("<h1>28 de diciembre – 3 de enero</h1>"));
        let html = render_page("X", date("2026-12-01"), date("2026-11-30"), &c, "");
        assert!(html.contains("<h1>30 de noviembre – 6 de diciembre</h1>"));
    }

    #[test]
    fn page_is_light_and_private() {
        let c = clock();
        let html = render_page("X", c.today, date("2026-12-07"), &c, "");
        assert!(html.contains(r#"<meta name="color-scheme" content="light only">"#));
        assert!(!html.contains("prefers-color-scheme"));
        assert!(html.contains(r#"<meta name="robots" content="noindex, nofollow">"#));
        assert!(html.contains(r#"<meta name="referrer" content="no-referrer">"#));
        assert!(html.contains("border-radius: 999px"));
        assert_eq!(html.matches("border-radius").count(), 1, "only badges are rounded");
    }

    // ---------- HTTP, against the database ----------
    // Requires DATABASE_URL pointing to a database with the migrations applied.

    mod http {
        use super::*;
        use axum::body::to_bytes;
        use sqlx::PgPool;
        use std::sync::Arc;

        const PASSWORD: &str = "correct-horse-battery";

        async fn state() -> AppState {
            dotenvy::dotenv().ok();
            let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
            sqlx::migrate!("./migrations").run(&db).await.unwrap();
            AppState {
                db,
                http: reqwest::Client::new(),
                cfg: crate::Config {
                    anthropic_api_key: String::new(),
                    model: String::new(),
                    model_effort: "low".into(),
                    model_thinking: false,
                    ycloud_api_key: None,
                    ycloud_webhook_secret: "test".into(),
                    bot_pause_min: 120,
                    batch_quiet: std::time::Duration::from_millis(500),
                    admin_password: Some(PASSWORD.into()),
                },
                batcher: Arc::new(Default::default()),
            }
        }

        /// A throwaway business with one court and the given bookings
        /// (local date, local start hour, customer, status). Removed by `drop_business`.
        struct TestBiz {
            id: Uuid,
            name: String,
            token: String,
        }

        async fn make_business(db: &PgPool, bookings: &[(&str, u32, &str, &str)]) -> TestBiz {
            let tag = Uuid::new_v4().simple().to_string();
            let name = format!("Test {}", &tag[..8]);
            let (id, token): (Uuid, String) = sqlx::query_as(
                "insert into businesses (name, wa_number) values ($1, $2) returning id, admin_token",
            )
            .bind(&name)
            .bind(format!("test-{tag}"))
            .fetch_one(db)
            .await
            .unwrap();
            let court: Uuid = sqlx::query_scalar(
                "insert into courts (business_id, name, court_type, price_per_hour)
                 values ($1, 'Fútbol 5 - Cancha 1', 'futbol5', 70000) returning id",
            )
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap();
            for (day, hour, who, status) in bookings {
                sqlx::query(
                    "insert into bookings (business_id, court_id, slot, customer_name, customer_phone, status)
                     values ($1, $2, tstzrange(($3::date + make_time($4, 0, 0)) at time zone 'America/Bogota',
                                               ($3::date + make_time($4, 0, 0)) at time zone 'America/Bogota' + interval '1 hour'),
                             $5, '573001112233', $6)",
                )
                .bind(id)
                .bind(court)
                .bind(date(day))
                .bind(*hour as i32)
                .bind(*who)
                .bind(*status)
                .execute(db)
                .await
                .unwrap();
            }
            TestBiz { id, name, token }
        }

        async fn drop_business(db: &PgPool, b: &TestBiz) {
            for sql in [
                "delete from bookings where business_id = $1",
                "delete from courts where business_id = $1",
                "delete from businesses where id = $1",
            ] {
                sqlx::query(sql).bind(b.id).execute(db).await.unwrap();
            }
        }

        async fn business_get(st: &AppState, token: &str, date: Option<&str>) -> (StatusCode, HeaderMap, String) {
            let q = DayQuery { date: date.map(Into::into) };
            body(business_page(State(st.clone()), Path(token.into()), Query(q)).await).await
        }

        async fn operator_get(st: &AppState, headers: HeaderMap, date: Option<&str>) -> (StatusCode, HeaderMap, String) {
            let q = DayQuery { date: date.map(Into::into) };
            body(bookings_page(State(st.clone()), Query(q), headers).await).await
        }

        async fn body(r: Response) -> (StatusCode, HeaderMap, String) {
            let (status, headers) = (r.status(), r.headers().clone());
            let bytes = to_bytes(r.into_body(), usize::MAX).await.unwrap();
            (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
        }

        // A week far from today so real bookings and "today" don't get in the way:
        // Mon 13 – Sun 19 Jan 2031.
        const DAY: &str = "2031-01-15";

        #[tokio::test]
        async fn business_link_shows_only_its_own_bookings() {
            let st = state().await;
            let a = make_business(&st.db, &[(DAY, 19, "Cliente De A", "confirmed")]).await;
            let b = make_business(&st.db, &[(DAY, 19, "Cliente De B", "confirmed")]).await;

            let (status, headers, html) = business_get(&st, &a.token, Some(DAY)).await;
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains("Cliente De A"));
            assert!(!html.contains("Cliente De B"));
            assert!(!html.contains(&b.name));
            assert!(html.contains(&format!(r#"<div class="brand">{}</div>"#, a.name)));
            assert!(!html.contains(r#"<h2 class="biz">"#));
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(headers["x-robots-tag"], "noindex, nofollow");

            let (_, _, html) = business_get(&st, &b.token, Some(DAY)).await;
            assert!(html.contains("Cliente De B"));
            assert!(!html.contains("Cliente De A"));

            drop_business(&st.db, &a).await;
            drop_business(&st.db, &b).await;
        }

        #[tokio::test]
        async fn business_link_rejects_bad_tokens() {
            let st = state().await;
            let a = make_business(&st.db, &[]).await;
            assert_eq!(a.token.len(), 48);

            let unknown = "0".repeat(48);
            let upper = a.token.to_uppercase();
            let not_hex = format!("{}zz", &a.token[..46]);
            let short = &a.token[..47];
            let injection = format!("{}' or '1'='1", &a.token[..36]);
            for token in [unknown.as_str(), upper.as_str(), not_hex.as_str(), short, "", injection.as_str()] {
                let (status, _, html) = business_get(&st, token, None).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{token:?}");
                assert!(!html.contains(&a.name));
            }
            drop_business(&st.db, &a).await;
        }

        #[tokio::test]
        async fn shows_the_selected_week_only() {
            let st = state().await;
            let a = make_business(
                &st.db,
                &[
                    (DAY, 19, "Esta Semana", "confirmed"),
                    ("2031-01-19", 10, "El Domingo", "confirmed"),
                    ("2031-01-12", 19, "Semana Pasada", "confirmed"),
                    ("2031-01-20", 19, "Semana Siguiente", "confirmed"),
                    (DAY, 20, "Cancelada", "cancelled"),
                ],
            )
            .await;

            let (_, _, html) = business_get(&st, &a.token, Some(DAY)).await;
            assert!(html.contains("<h1>13 – 19 de enero</h1>"));
            assert!(html.contains("Esta Semana"));
            assert!(html.contains("El Domingo"));
            assert!(!html.contains("Semana Pasada"));
            assert!(!html.contains("Semana Siguiente"));
            assert!(!html.contains("Cancelada"));
            assert!(html.contains(r#"<span class="pday">Miércoles 15</span>"#));
            assert!(html.contains(r#"<div class="psum">1 reserva</div>"#));

            // The arrows lead to the neighbouring weeks, and those show their own bookings.
            assert!(html.contains(r#"href="?date=2031-01-06""#));
            assert!(html.contains(r#"href="?date=2031-01-20""#));
            let (_, _, next) = business_get(&st, &a.token, Some("2031-01-20")).await;
            assert!(next.contains("Semana Siguiente"));
            assert!(!next.contains("Esta Semana"));

            drop_business(&st.db, &a).await;
        }

        #[tokio::test]
        async fn late_bookings_stay_on_their_local_day() {
            // 22:00 in Bogotá is 03:00 UTC the next day: it must still show on Wednesday at 10 pm.
            let st = state().await;
            let a = make_business(&st.db, &[(DAY, 22, "Tarde Noche", "confirmed")]).await;
            let (_, _, html) = business_get(&st, &a.token, Some(DAY)).await;
            assert!(cell(&html, "10 pm", 2).contains("Tarde Noche"));
            assert!(html.contains(r#"<span class="time">10:00 pm</span><span class="who">Tarde Noche</span>"#));
            let (_, _, thursday) = business_get(&st, &a.token, Some("2031-01-16")).await;
            assert!(thursday.contains(r#"<div class="psum">Sin reservas</div>"#));
            drop_business(&st.db, &a).await;
        }

        #[tokio::test]
        async fn invalid_date_falls_back_to_today() {
            let st = state().await;
            let a = make_business(&st.db, &[]).await;
            for bad in ["mañana", "2031-02-30", "15/01/2031", "<script>"] {
                let (status, _, html) = business_get(&st, &a.token, Some(bad)).await;
                assert_eq!(status, StatusCode::OK, "{bad}");
                assert!(html.contains(r#"<span class="tag">Hoy</span>"#), "{bad}");
                assert!(!html.contains("<script>\""), "{bad}");
            }
            drop_business(&st.db, &a).await;
        }

        #[tokio::test]
        async fn operator_page_needs_the_password() {
            let st = state().await;
            let a = make_business(&st.db, &[(DAY, 19, "Para El Operador", "confirmed")]).await;

            let (status, headers, html) = operator_get(&st, HeaderMap::new(), Some(DAY)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(headers[header::WWW_AUTHENTICATE].to_str().unwrap().starts_with("Basic"));
            assert!(!html.contains("Para El Operador"));

            let (status, _, html) = operator_get(&st, basic("admin:wrong-password!"), Some(DAY)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(!html.contains("Para El Operador"));

            // Right password: every business, each under its own heading.
            let (status, headers, html) = operator_get(&st, basic(&format!("admin:{PASSWORD}")), Some(DAY)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert!(html.contains(r#"<div class="brand">Todas las canchas</div>"#));
            assert!(html.contains(&format!(r#"<h2 class="biz">{}</h2>"#, a.name)));
            assert!(html.contains("Para El Operador"));

            drop_business(&st.db, &a).await;
        }

        #[tokio::test]
        async fn operator_page_is_off_without_a_password() {
            let mut st = state().await;
            st.cfg.admin_password = None;
            let (status, _, _) = operator_get(&st, basic("admin:anything-at-all"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
}
