# Hot-Reloading Plaid WASM Rules

Status: implemented as an optional runtime feature.

Hot reload replaces compiled `.wasm` rules while Plaid is running. It is disabled unless `[loading.hot_reload]` is configured.

## Runtime Behavior

- Plaid loads `module_dir` at boot and creates a `ModuleRegistry` containing the initial `PlaidModules` snapshot.
- If hot reload is enabled, a background task periodically fetches a manifest.
- The manifest is verified, parsed, and validated.
- Modules whose filename and SHA-256 digest match the current snapshot are reused.
- Changed and new modules are downloaded, verified, and compiled in a blocking thread.
- A complete replacement `PlaidModules` snapshot is built and atomically swapped into the registry.
- Executor threads take one registry snapshot per message, so a message's fan-out uses one rule generation.
- In-flight executions keep their old module `Arc` alive.
- Storage byte accounting and the cache namespace are owned by the rule's namespace, not by a compiled module, and are shared by every live version of the rule. A replacement, or a rule removed and re-added while an older version is still running, cannot end up with a second counter or a second cache.
- Each compiled generation pins its cache namespace when it is loaded, and every invocation of that generation uses it. A message dispatched from an older snapshot therefore keeps its cache even if the rule is retired or replaced before the invocation starts.
- Rules absent from a validated manifest are removed, their cache namespace is retired, and the storage counter is dropped once no live version references it.
- If a module fails to download, verify, or compile, its previous version remains active.
- A reload with failures is retried on the next poll. The cached manifest digest is cleared on a partial install, so republishing a previously applied manifest is re-applied instead of being skipped.
- If a manifest would remove all rules, a warning is logged before the empty snapshot is applied.

Configuration, secrets, limits, log-type overrides, persistent-response sizes, webhooks, and thread pools are not hot-reloaded.

## Rule Identity

- Rule identity is the `.wasm` filename.
- Content identity is the SHA-256 digest of the WASM bytes.
- Renaming a rule is treated as removing the old rule and adding a new one.
- Storage namespaces, cache namespaces, persistent responses, log-type overrides, and webhook response-rule references are keyed by the stable filename.

## Configuration

### S3 source

```toml
[loading.hot_reload]
enabled = true
interval_seconds = 300
startup_jitter_seconds = 30

[loading.hot_reload.source]
type = "s3"
bucket = "my-plaid-rules-bucket"
manifest_key = "plaid-rules/main/manifest.json"
blob_prefix = "plaid-rules" # optional

[loading.hot_reload.source.authentication] # empty = runtime IAM role

[loading.hot_reload.signature]
type = "kms"
key_id = "<kms-key-id>"
# signature_uri = "plaid-rules/main/manifest.json.sig" # optional
```

Fields:

- `interval_seconds`: poll interval. Defaults to `300`.
- `startup_jitter_seconds`: upper bound of a random delay before the first poll, so replicas started together do not poll together. Defaults to `30`.
- `max_manifest_bytes`: defaults to `2 MiB`.
- `max_module_bytes`: defaults to `64 MiB`.
- `max_modules`: defaults to `2048`.
- `manifest_key`: S3 key of the manifest.
- `blob_prefix`: optional prefix prepended to each manifest `blob` key.
- `source.authentication`: S3 authentication. An empty table uses IAM.
- `signature.key_id`: KMS key ID, ARN, or alias.
- `signature.signature_uri`: optional signature object key. Defaults to `<manifest_key>.sig`.
- `signature.authentication`: optional KMS authentication override; otherwise the S3 source authentication is used.

The KMS backend verifies `ECDSA_SHA_256` signatures.

### Pinned public key

```toml
[loading.hot_reload.signature]
type = "public_key"
algorithm = "ecdsa_p384_sha384"
public_key = """
-----BEGIN PUBLIC KEY-----
MHYwEAYHKoZIzj0CAQYFK4EEACIDYgAE...
-----END PUBLIC KEY-----
"""
```

Supported algorithms:

- `ecdsa_p384_sha384`
- `rsa_pkcs1_sha256`, `rsa_pkcs1_sha384`, `rsa_pkcs1_sha512`
- `rsa_pss_sha256`, `rsa_pss_sha384`, `rsa_pss_sha512`

Supported key formats:

- PEM SubjectPublicKeyInfo
- PEM PKCS#1 RSA public key
- Base64 DER SubjectPublicKeyInfo
- Hex DER
- SEC1 point for ECDSA

RSA keys must be 2048–4096 bits. Keys are parsed and validated at startup.

### Local source

```toml
[loading.hot_reload]
enabled = true
interval_seconds = 300

[loading.hot_reload.source]
type = "local"
manifest_path = "/plaid-storage/modules/manifest.json"

[loading.hot_reload.signature]
type = "none"
```

Local blob paths are resolved relative to the manifest directory. S3 blob values are object keys, optionally prefixed with `blob_prefix`.

For a local source, keep the manifest, the blobs, and the detached signature outside `module_dir`. Plaid loads every file in `module_dir` at boot and expects `.wasm`, so a `manifest.json` or `manifest.json.sig` staged there fails the boot load (and panics when `panic_on_module_load_failure` is set).

### Signature verification modes

- `type = "none"`: no manifest signature verification.
- `type = "kms"`: verifies the manifest SHA-256 digest with AWS KMS.
- `type = "public_key"`: verifies the manifest locally with a pinned key.

KMS and pinned-key verification accept the digest in raw, base64, or hexadecimal form.

The detached signature path defaults to `<manifest location>.sig` and can be overridden with `signature_uri`.

## Manifest Format

```json
{
  "schema": 1,
  "generation": "2026-12-09T12:00:00Z-main-abc1234",
  "modules": [
    {
      "name": "danger_differ.wasm",
      "sha256": "b1946ac92492d2347c6235b4d2611184...",
      "size": 184223,
      "blob": "blobs/b1946ac92492...wasm",
      "signatures": []
    }
  ]
}
```

- `schema` must be `1`.
- `generation` is a non-empty identifier used in logs.
- `modules` is the complete authoritative rule set for that generation.
- `name` must be a simple `.wasm` filename.
- `sha256` must be 64 hexadecimal characters.
- `size` is optional; when present it must match the downloaded byte length.
- `blob` must not be absolute or contain `..`.
- `signatures` contains detached SSH signatures when `[loading.module_signing]` is enabled.

The manifest is accepted only when its schema, generation, module names, paths, sizes, and digests are valid. Duplicate module names, oversized values, and path traversal are rejected.

## Objects Read by the Runtime

- Manifest: the object named by `manifest_key` or `manifest_path`.
- Signature: the object named by `signature_uri`, or `<manifest location>.sig` by default, unless `signature.type = "none"` is configured.
- Blobs: one object per manifest entry, addressed by `blob` and optionally `blob_prefix`.

## Backward Compatibility

- With no `[loading.hot_reload]` section, Plaid starts no reload task and creates no S3 client. It loads `module_dir` exactly as before.
- If hot reload is enabled but no valid manifest is available, Plaid boots from `module_dir`, logs polling failures, and continues running the boot rules.
- `module_dir` is read only at boot. Replacing files while Plaid is running does not reload them.
- The boot-time `module_dir` remains the fallback when reload is not configured.
