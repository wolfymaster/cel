use xxhash_rust::xxh3::xxh3_64;

/// Version of every persisted hash: body hashes in an extraction and review item ids. Bump it
/// whenever the hash function or what is fed to it changes; reconciling across versions is refused
/// because every body hash would read as changed.
pub const HASH_SCHEME: u32 = 1;

/// XXH3-64, whose output is fixed by its specification, so hashes persist across builds.
pub(crate) fn hash64(bytes: &[u8]) -> u64 {
    xxh3_64(bytes)
}
