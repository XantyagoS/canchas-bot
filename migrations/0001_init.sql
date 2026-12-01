-- Initial schema: multi-tenant from day one. WhatsApp goes through YCloud only.
create extension if not exists btree_gist;
create extension if not exists pgcrypto;

create table businesses (
    id            uuid primary key default gen_random_uuid(),
    name          text not null,
    -- The business's WhatsApp number, digits only, no '+' (e.g. 573001112233).
    -- YCloud webhooks carry it, so it tells us which business each message belongs to.
    wa_number     text unique not null,
    timezone      text not null default 'America/Bogota',
    opening_time  time not null default '08:00',
    closing_time  time not null default '23:00'
);

create table courts (
    id             uuid primary key default gen_random_uuid(),
    business_id    uuid not null references businesses(id),
    name           text not null,
    court_type     text not null,        -- 'futbol5', 'futbol7', 'volley'...
    price_per_hour integer not null      -- in pesos
);

create table bookings (
    id             uuid primary key default gen_random_uuid(),
    business_id    uuid not null references businesses(id),
    court_id       uuid not null references courts(id),
    slot           tstzrange not null,
    customer_name  text not null,
    customer_phone text not null,
    status         text not null default 'confirmed',  -- 'confirmed' | 'cancelled'
    created_at     timestamptz not null default now(),
    -- Postgres prevents two overlapping confirmed bookings on the same court.
    constraint no_overlapping_bookings
        exclude using gist (court_id with =, slot with &&) where (status = 'confirmed')
);

-- Conversation memory (only the user's text and the agent's final reply).
create table messages (
    id             bigserial primary key,
    business_id    uuid not null references businesses(id),
    customer_phone text not null,
    role           text not null,   -- 'user' | 'assistant'
    content        text not null,
    created_at     timestamptz not null default now()
);
create index messages_conversation on messages (business_id, customer_phone, id desc);

-- Webhook deduplication (YCloud may resend the same event).
create table processed_events (
    event_id    text primary key,
    received_at timestamptz not null default now()
);

-- When the staff replies by hand from the WhatsApp Business App,
-- the bot stays quiet with that customer until `until`.
create table bot_pauses (
    business_id    uuid not null references businesses(id),
    customer_phone text not null,
    until          timestamptz not null,
    primary key (business_id, customer_phone)
);

-- Seed data
with b as (
    insert into businesses (name, wa_number)
    values ('Tercer Tiempo', '573232668921')
    returning id
)
insert into courts (business_id, name, court_type, price_per_hour)
select b.id, c.name, c.court_type, c.price
from b, (values
    ('Fútbol 5 - Cancha 1', 'futbol5', 70000),
    ('Fútbol 5 - Cancha 2', 'futbol5', 70000),
    ('Fútbol 7 - Cancha 1', 'futbol7', 100000),
    ('Fútbol 7 - Cancha 2', 'futbol7', 100000),
    ('Fútbol 7 - Cancha 3', 'futbol7', 100000),
    ('Volley - Cancha 1',   'volley',  50000),
    ('Volley - Cancha 2',   'volley',  50000),
    ('Volley - Cancha 3',   'volley',  50000),
    ('Volley - Cancha 4',   'volley',  50000),
    ('Volley - Cancha 5',   'volley',  50000)
) as c(name, court_type, price);
