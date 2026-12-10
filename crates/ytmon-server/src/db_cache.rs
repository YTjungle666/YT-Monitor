const BYTES_PER_MIB: usize = 1024 * 1024;
const MIN_MB: u32 = 8;
const MAX_MB: u32 = 128;

pub(crate) const DEFAULT_MB: u32 = 64;

pub(crate) fn effective_mb(configured: Option<u32>) -> u32 {
    configured.unwrap_or(DEFAULT_MB).clamp(MIN_MB, MAX_MB)
}

pub(crate) fn bytes(cache_mb: u32) -> usize {
    cache_mb as usize * BYTES_PER_MIB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_bounds_are_fixed() {
        assert_eq!(effective_mb(None), 64);

        for (configured, effective) in [(0, 8), (1, 8), (8, 8), (64, 64), (128, 128), (129, 128)] {
            assert_eq!(effective_mb(Some(configured)), effective);
        }
    }
}
