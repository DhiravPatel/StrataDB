# Threat model (initial, spec §18.1)

## Assets
Tenant log data; credentials/tokens (future); data-directory integrity;
availability of ingestion and queries.

## Trust boundaries
1. Network clients → server (future): untrusted.
2. Authenticated principal → tenant scope: tenant derived from identity only.
3. Process ↔ data directory: trusted filesystem, but contents are validated
   (they may be corrupted or tampered with by anyone with disk access).
4. Operator with filesystem access = full administrator (cannot be mitigated in-process).

## Threats and current mitigations
| Threat | Mitigation (status) |
|--------|---------------------|
| Cross-tenant read | Snapshot is tenant-scoped; segments are single-tenant in per-tenant dirs; executor rejects foreign rows/segments (implemented, tested) |
| Server-wide facts through SQL | System tables with numbers of the whole server need `cluster.read`, checked and audited for each query like the endpoint; other tenants are not named; no paths (ADR-0067; implemented, tested) |
| Tenant spoofing via payload | Payload `tenant_id` never sets tenant; engine rejects mismatched batches (implemented, tested) |
| Path traversal via tenant/segment names | Tenant alphabet `[A-Za-z0-9_-]`; segment paths derived, never read from manifest; symlinks ignored (implemented, tested) |
| Malicious/corrupt persisted bytes | CRC-32C everywhere; bounded decoders that never panic or over-allocate (implemented, property-tested); fuzzing pending |
| Silent data loss from corruption | Fail-closed recovery; quarantine instead of delete (implemented, tested) |
| Malicious queries (CPU/memory/stack) | Parser length/depth/IN limits, which also keep every accepted query within half a thread's stack; timeouts, cancellation, row/result/memory budgets; LIKE without regex backtracking blowup (implemented, tested) |
| Oversized events/batches | Validation limits; WAL record size limit (implemented); HTTP body limits (pending server) |
| Unauthenticated access | Bearer API tokens on every data endpoint; no default credentials; health/ready/version reveal no data (implemented, tested) |
| Token theft from disk | Only SHA-256 verifiers stored, file 0600; constant-time compare (implemented, tested) |
| Network interception | TLS 1.2/1.3 via rustls; non-loopback bind requires TLS or an explicit insecure flag (implemented, tested) |
| Slow-handshake DoS | handshake timeout 10 s, ≤ 256 concurrent handshakes, ≤ 64 of them per client address (implemented, tested) |
| Slow or silent clients | Open connections capped in all and per client address (IPv6: /64; loopback and trusted proxies exempt); configurable limits on the time for a request head, an idle connection, a request body and a client that takes no response data; disconnects cancel their queries (implemented, tested; ADR-0068). An attacker with several addresses can still hold every connection |
| Large bodies from clients without a valid token | Token and permission are checked before the body is read; what still arrives is dropped, at most 10 s and 64 MiB (implemented, tested) |
| Forged client address | `X-Forwarded-For` is read only from configured proxies, from its end (implemented, tested) |
| Repudiation / forged audit records | hash-chained audit log through all its files, fail-closed for admin actions (implemented, tested; ADR-0069); tamper-evident only |
| Disk exhaustion | free-space reserve pauses writes with retryable 429; compaction/backup check space first (implemented, tested) |
| Credential stuffing | 256-bit random tokens; more than 10 failures/s of a client → 429, counted per client in the audit log. Other clients, and valid tokens from the same address, are not affected (implemented, tested) |
| Audit log flooding by failed logins | At most 50 records/s over all clients plus one count per second, which names the clients with the most; written off the network threads (implemented, tested; ADR-0022). Files are rotated; removal of old ones is optional and recorded (ADR-0069) |
| Information leakage via errors | Corruption/I/O/internal errors replaced by a generic message; details logged server-side (implemented) |
| Request floods | Body cap 8 MiB, ingest/query semaphores → 429 (implemented, tested) |
| Credential leakage in logs | Tokens are never logged; plaintext printed only once at creation; `AppState` Debug omits token data |
| Tampering with data files | Plaintext directories: CRC detects accidents only. Encrypted directories (ADR-0024): AES-GCM authenticates every segment block, manifest and WAL frame (tampering → corruption error, never silent) |
| Supply chain | Minimal deps, all permissive licenses, lockfile committed; `cargo audit`/`cargo deny` in CI **pending installation** |
| Data at rest exposure | Files 0600, dirs 0700; optional encryption at rest (ADR-0024): segments, manifest, WAL and backups sealed with AES-256-GCM, KEK outside the data directory. Not covered: memory/swap/core dumps, file metadata, token store and audit log (no event data) |
| Key compromise / loss | KEK file must be 0600 (enforced); KEK rotation without data rewrite; lost KEK = data loss by design (runbook) |
