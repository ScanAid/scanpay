# storage

Encrypted object storage client (KYB documents, statement files, media).

**Not built until D-13 is decided** (06 open-decision register): no persistent file uploads, no object-storage implementation, and no temporary file store as a workaround. File-like output is streamed in the response.

Infra crates talk to external services only. They hold no business rules and own no tables; only the backend holds provider credentials, which come from the secret store and are never logged.
