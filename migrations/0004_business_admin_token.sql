-- Private link per business: /admin/<admin_token> shows only that business's bookings.
-- 24 random bytes = 48 hex characters: impossible to guess. Rotate it with
--   update businesses set admin_token = encode(gen_random_bytes(24), 'hex') where ...;
alter table businesses
    add column admin_token text not null unique default encode(gen_random_bytes(24), 'hex');
