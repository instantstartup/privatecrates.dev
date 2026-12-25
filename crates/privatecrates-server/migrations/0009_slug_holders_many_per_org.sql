-- An organisation keeps every registry name it was served under until the lapse frees them all: many rows per
-- organisation. The index serves the lapse's lookups by organisation, which the unique constraint's index did.
alter table slug_holders drop constraint slug_holders_org_id_key;

create index slug_holders_org_id on slug_holders (org_id);
