-- General information the bot can share when customers ask (address, how to get there...).
-- All optional: when empty, the bot says it doesn't have that detail.
alter table businesses
    add column address       text,
    add column city          text,
    add column directions    text,
    add column map_url       text,
    add column contact_phone text,
    add column extra_info    text;
