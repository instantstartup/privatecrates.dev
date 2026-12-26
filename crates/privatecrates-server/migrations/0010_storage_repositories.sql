-- The storage repository holding each organisation's crates, recorded once it holds one: from then on the organisation
-- is served from that repository alone, found by its ID whatever it is renamed to (SPEC §5). `repo_full_name` is the
-- name it was last seen under. It names no crate. An organisation's row is deleted with its `slug_holders` row, when it
-- is freed or on its deletion request.
create table storage_repositories (
    org_id bigint primary key,
    repo_id bigint not null,
    repo_full_name text not null,
    recorded_at timestamptz not null default now()
);
