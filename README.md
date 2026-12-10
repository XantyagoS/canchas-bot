# canchas-bot

WhatsApp court-booking agent, in Rust. Multi-tenant sketch: axum + sqlx/Postgres + a hand-written agent loop against the Claude API. WhatsApp goes through [YCloud](https://www.ycloud.com) in coexistence mode, so the staff can keep using the WhatsApp Business App on the same number.

```
src/
  main.rs     → axum server, config, /chat development endpoint
  agent.rs    → the agent loop (LLM <-> tools) and the system prompt
  tools.rs    → tools + JSON Schemas + integration tests
  inbound.rs  → reply to customers; pause the bot when the staff writes by hand
  batcher.rs  → groups messages a customer sends in a row; one batch at a time per customer
  ycloud.rs   → YCloud webhook (signature, customer messages, staff echoes) and sending
  admin.rs    → bookings pages: /admin/<token> per business, /admin for the operator
migrations/
  0001_init.sql → schema + seed data
```

## Step by step

### 1. Database

```bash
docker compose up -d
cp .env.example .env      # and set your ANTHROPIC_API_KEY
```

Migrations run automatically on startup (`sqlx::migrate!`). They create the business "Tercer Tiempo" with 10 courts (2 fútbol 5, 3 fútbol 7, 5 volley).

### 2. Tool tests (no LLM)

```bash
cargo test
```

They check: availability, creation, **double-booking rejection** (the Postgres `exclude using gist` constraint), cancellation only by the booking's owner, date/time validation, and YCloud webhook signatures.

### 3. Talk to the agent locally

Set `DEV_CHAT=true` in `.env` (never in production: `/chat` trusts any phone it is given) and run:

```bash
cargo run
```

In another terminal:

```bash
curl -s localhost:3000/chat -H 'content-type: application/json' \
  -d '{"phone":"3001234567","text":"Hola, ¿tienen cancha de 5 mañana a las 8 de la noche?"}' | jq

curl -s localhost:3000/chat -H 'content-type: application/json' \
  -d '{"phone":"3001234567","text":"Listo, a nombre de Juan"}' | jq
```

With `RUST_LOG=canchas_bot=debug` the console shows which tools the agent calls, with what input and what it gets back. That's how you see how it "thinks".

Ideas to break it: "el otro sábado", "a las 6 am", "cancela mi reserva", "¿cuánto vale?", asking about something unrelated to courts.

### 4. Connect WhatsApp through YCloud

1. Create a YCloud account and generate an **API Key** (Developer → API Keys) → `YCLOUD_API_KEY`.
2. Connect the business's number **in coexistence mode** (WhatsApp Business App) from the YCloud dashboard.
   Meta requirements: the number must have been active on WhatsApp Business for at least 7 days, and the staff must open the app at least every 14 days.
3. Register the business with its number (digits only):
   ```sql
   update businesses set wa_number = '573001112233' where name = 'Tercer Tiempo';
   ```
4. In YCloud → Developer → Webhooks, create an endpoint `https://<your-server>/ycloud/webhook` with these events:
   - `whatsapp.inbound_message.received` (customer messages)
   - `whatsapp.smb.message.echoes` (what the staff writes from their app)

   Copy the endpoint's *secret* → `YCLOUD_WEBHOOK_SECRET`.
5. To test locally, expose your server:
   ```bash
   cloudflared tunnel --url http://localhost:3000   # or: ngrok http 3000
   ```
6. Message the business's number from another WhatsApp. Then reply by hand from the staff's app and check that the bot goes quiet with that customer (`BOT_PAUSE_MIN`, 120 by default).

> Check YCloud's terms to confirm you can operate third-party numbers (your customers') from your account.

### 5. Bookings pages

A compact week grid (columns = days, rows = hours, one pill badge per booking with the customer's name and a line icon for the court type; light theme only) next to the list of the selected day's bookings, grouped by court type. Tap a booking to message the customer on WhatsApp. Tap a day to select it; the arrows change the week (`?date=YYYY-MM-DD`). Past hours are dimmed, a thin green line marks the current time, and the page refreshes every minute. On a phone the day list goes on top and the week scrolls sideways.

- **Business owner:** each business has a private link, `/admin/<admin_token>`, showing only its bookings. Get it with:
  ```sql
  select name, 'https://<your-domain>/admin/' || admin_token as link from businesses;
  ```
  If a link leaks, rotate it (the old one stops working at once):
  ```sql
  update businesses set admin_token = encode(gen_random_bytes(24), 'hex') where wa_number = '57...';
  ```
- **Operator:** set `ADMIN_PASSWORD` (12+ characters) and open `/admin` to see every business. The browser asks for a login: any username, that password.

### 6. Deploy

Anywhere that runs a binary and has Postgres: Fly.io, Railway, a VPS. `cargo build --release` and you're done.

## Design decisions

- **The model never touches the database.** It asks for tools; `tools.rs` validates and executes. The `business_id` and phone are set by the server (`Ctx`), never by the model, so a customer can't see or cancel other people's bookings, or another business's.
- **Double bookings are impossible by design**: `exclude using gist (court_id with =, slot with &&)`. Error `23P01` is turned into a message the agent understands and explains to the customer.
- **Simple memory**: only the user's text and the final reply are stored (not the `tool_use`/`tool_result` blocks), so the history never ends up with broken pairs.
- **The staff is in charge**: if they write to a customer by hand (echo), the bot pauses with that customer and stores the message as context for when it resumes.
- **Messages in a row become one reply**: the bot waits until the customer stops typing for `BOT_BATCH_QUIET_MS` (2500 by default, at most 10 s), then answers everything at once. A customer's messages are never processed in parallel.
- **Webhook**: replies 200 immediately and processes with `tokio::spawn`; dedupe by event `id`; `YCloud-Signature` always verified (HMAC-SHA256, 5-minute tolerance). The bot won't start without `YCLOUD_WEBHOOK_SECRET`.
- **Abuse and cost limits**: 3 bookings per phone per day, bookings up to 60 days ahead, customer text cut at 1000 characters, 30 bot replies per phone per hour, 20 s timeout on every outgoing HTTP call.
- **Privacy in logs**: phones are masked (`***4567`) and message text is never logged at `info`. Database errors stay in the logs; the customer gets a generic message.
- **Payment**: in person at the venue. The bot never asks for payment details.
- **Queries use `sqlx::query` (runtime)** so the project compiles without a database. When you want, switch them to `sqlx::query!` for compile-time checking.
- **Language**: the code is in English only. Everything the customer sees (agent replies, fallback messages) is in Colombian Spanish.

## TODO

- [ ] Hours per court and weekday, and a blocks table (maintenance, tournaments).
- [ ] Automatic reminder before the booking (needs Meta-approved templates if more than 24 h passed since the customer's last message).
- [ ] Audio: transcribe voice notes before passing them to the agent.
- [ ] Web dashboard for the court owner.
- [ ] Notify the owner when a booking comes in or is cancelled.
- [ ] Cost cap per business.
