# Asset cache optimization

## Goal

Reduce asset synchronization latency on loopback and networks by removing
whole-archive merging and repeated extraction work from the client cache.

## Scope

- Keep the existing `ServerMessage::AssetManifest`, `AssetRequest`,
  `AssetDownload`, and `AssetUpdate` wire protocol unchanged.
- Maintain an immutable blob cache keyed by asset checksum.
- Apply downloaded delta paks entry-by-entry.
- Reuse matching blobs without rebuilding `assets.pak`.
- Reconcile an extracted path view from the persistent manifest.
- Migrate an existing `fastpak` cache once.
- Cache server-generated delta paks and serve immutable HTTP responses with
  appropriate cache headers.
- Preserve network transport through HTTP(S); loopback clients benefit from
  cache and disk-path optimizations rather than a separate protocol in this
  change.

## Non-goals

- No change to `AssetHash` or the asset packet format.
- No CDN/object-store integration.
- No range-download implementation.
- No replacement of `fastpak` as the runtime archive format.

## Acceptance criteria

- A missing asset writes only that entry to the blob cache.
- An unchanged asset does not download or rewrite its extracted file.
- The client no longer calls `fastpack::merge` for normal asset synchronization.
- Existing `assets.pak` caches migrate without losing assets.
- Server returns a cached delta for the same ordered set of missing assets.
- HTTP responses include `ETag`, `Cache-Control`, `Content-Type`, and
  `Content-Length`.
- Targeted client/server tests pass.

## Likely files

- `client/src/assets.rs`
- `server/src/assets.rs`
- `crates/fastpak/src/**`
