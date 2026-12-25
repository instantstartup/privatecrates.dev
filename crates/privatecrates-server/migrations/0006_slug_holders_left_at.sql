-- When a registry name's holder stopped using PrivateCrates: the discovery that first found neither of our Apps
-- installed for it. Null while it uses PrivateCrates. Discovery deletes the row 6 years after this, which frees the name
-- (SPEC §10.1). An older build inserts rows without it, which reads as still using PrivateCrates.
alter table slug_holders add column left_at timestamptz;

create index slug_holders_left on slug_holders (left_at) where left_at is not null;
