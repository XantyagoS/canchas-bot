-- Bookings look courts up by name (case-insensitive), so names must be unique per business.
create unique index courts_business_name on courts (business_id, lower(name));
