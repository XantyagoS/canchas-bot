-- Handy queries for the local canchas DB.
-- Put the cursor inside a query and press F5 (or select it and press F5).

-- Businesses and their courts
select b.name as business, b.wa_number, c.name as court, c.court_type, c.price_per_hour
from businesses b
join courts c on c.business_id = b.id
order by b.name, c.court_type, c.name;

-- Number of courts per type
select court_type, count(*) as courts, max(price_per_hour) as price
from courts
group by court_type
order by court_type;

-- Upcoming confirmed bookings (Bogotá local time)
select c.name as court,
       lower(bk.slot) at time zone 'America/Bogota' as starts_at,
       upper(bk.slot) at time zone 'America/Bogota' as ends_at,
       bk.customer_name, bk.customer_phone
from bookings bk
join courts c on c.id = bk.court_id
where bk.status = 'confirmed'
  and upper(bk.slot) > now()
order by lower(bk.slot);

-- Last 50 messages across all conversations
select customer_phone, role, left(content, 120) as content, created_at
from messages
order by id desc
limit 50;

-- Full conversation with one customer (change the phone)
select role, content, created_at
from messages
where customer_phone = '573001234567'
order by id;

-- Bookings by status
select status, count(*) from bookings group by status;

-- Customers the bot is paused for (the staff wrote to them by hand)
select customer_phone, until at time zone 'America/Bogota' as until
from bot_pauses
where until > now();
