-- The last blob the registry committed at each index file's path, so that it serves an index file only while it holds
-- that blob. `written`: the server committed it. `history`: its storage App's verified commit wrote it before this record
-- was kept. `refused`: the server has committed nothing there, and history could not vouch for `blob_sha`; a null
-- `blob_sha` means nothing was judged yet. `pending_sha` is the blob a commit the server started but has not yet
-- recorded leaves there: it is served, and becomes `blob_sha`, once it is found there. The key is a SHA-256
-- fingerprint of the storage repository ID and the index file's path: it names no crate. `org_id` is the GitHub
-- organisation owning the storage repository: its rows are deleted with its `slug_holders` row, when it is freed or on
-- its deletion request.
create table index_heads (
    fingerprint bytea primary key,
    org_id bigint not null,
    blob_sha text,
    source text not null check (source in ('written', 'history', 'refused')),
    pending_sha text,
    recorded_at timestamptz not null default now()
);
create index index_heads_org_id on index_heads (org_id);

-- Keyed by content, so its verdicts cannot be carried over: a path with no row is judged by its history again, once.
drop table index_blobs;
