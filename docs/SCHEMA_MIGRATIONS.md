# Library schema changes

Released numbered migrations are immutable. Append a numbered migration and
raise `PRAGMA user_version` when a change requires readers or writers to
understand a new schema contract. Older binaries already reject any higher
version, so plan those releases with that upgrade requirement in mind.

A change to derived structures such as a search trigger may use a compatible
schema amendment at the existing version. Use this only when both definitions
give shipped readers and writers the same results with the same durable data
and invariants, including when an older binary writes after the amendment.
Keep the version gate in place and leave `user_version` alone. If compatibility
cannot be demonstrated, use a numbered migration.

Run compatible amendments during open, after the numbered migrations have
completed. Use an atomic write transaction and a durable completion check, such as the
installed trigger definition. Recheck completion under the write lock so
concurrent opens can safely race. A later numbered migration that supersedes
an amendment must retire it and handle libraries that opened with either
definition.

For an external-content FTS trigger, use actual `MATCH` queries to verify
that edits remove old matches and add new ones, and that moving the source
rowid moves its search entry. Check that skipped updates preserve both the
indexed text and its rowid. The meetings amendment preserves the original
insert, delete, and reindex behavior whenever the title or rowid changes.
