-- The index files' blobs the server has judged, so that it serves an index file only when its current blob is one the
-- registry wrote. `written`: the server committed it. `history`: its storage App's verified commit wrote it before this
-- record was kept. `refused`: neither could be shown. The key is a SHA-256 fingerprint of the storage repository ID,
-- the index file's path and its git blob sha: it names no crate, and cannot be turned back into one without the file.
-- A blob sha names its content, so a verdict never changes, except that the server writing a refused blob's exact
-- content makes it `written`. `org_id` is the GitHub organisation owning the storage repository: its rows are deleted
-- with its `slug_holders` row, when it is freed or on its deletion request.
create table index_blobs (
    fingerprint bytea primary key,
    org_id bigint not null,
    source text not null check (source in ('written', 'history', 'refused')),
    recorded_at timestamptz not null default now()
);
create index index_blobs_org_id on index_blobs (org_id);
