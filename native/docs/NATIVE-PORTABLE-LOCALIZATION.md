# Portable backup and WebDAV localization

This presentation-only source slice adds 206 static messages and 37 typed dynamic renderers for local native encrypted metadata backups, import selection and exact CAS review, file-selection and create-only receipts, and explicit WebDAV backup/restore.

The underlying file, encryption, transport, cancellation and catalog gates are unchanged. Display uses the same reviewed raw paths, addresses, revisions, escaped or original labels, SHA256 digests, ETag, condition, HTTP codes, snapshot IDs, and prior/target summaries. Existing no-overwrite and separate password prompts remain in place. A request not dispatched, a conflict, an unknown/possibly written result, and a server-reported acceptance still have separate messages. No password, credential reference, path or source information is newly imported or serialized. Tests exercise locale-specific receipt rendering and raw metadata retention; they do not need a remote service.

Raw protocol strings (HTTP verbs, If-Match and If-None-Match) are preserved. Previous receipts and staged summaries may retain the language they had when created. The MCP offline snapshot child and MobaXterm import UI are separate scopes. This source patch does not establish physical GUI/IME or remote service acceptance.
