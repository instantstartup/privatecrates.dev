-- Which organisation holds each registry name (slug): the organisation served under it, kept across restarts so that
-- no other organisation naming the same slug in its settings is ever served under it. One row per organisation.
create table slug_holders (
    slug text primary key,
    org_id bigint not null unique,
    claimed_at timestamptz not null default now()
);
