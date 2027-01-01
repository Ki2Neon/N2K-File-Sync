// PhotoKit exposes a resource's size only as we read its data. If the next
// item outgrows a partial batch, retry it as the first item on the next pass.
const RESERVE: u64 = 256 << 20;
const BATCH: u64 = 2 << 30;
const MIN_REMAINING: u64 = 32 << 20;

pub(super) fn export_limit(free: u64, staged: u64) -> Option<u64> {
    let available = free.saturating_sub(RESERVE);
    if staged == 0 {
        // A single large video can occupy more than a normal batch.
        return Some(available);
    }
    let left = available.min(BATCH).saturating_sub(staged);
    (left >= MIN_REMAINING).then_some(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_video_starts_its_own_batch() {
        let video = 3 << 30;
        let free = 5 << 30;
        assert!(export_limit(free, 1 << 20).unwrap() < video);
        assert!(export_limit(free, 0).unwrap() >= video);
        assert_eq!(export_limit(free, video), None);
    }

    #[test]
    fn export_keeps_disk_space_in_reserve() {
        assert_eq!(export_limit(RESERVE - 1, 0), Some(0));
        assert_eq!(export_limit(RESERVE + 123, 0), Some(123));
        assert_eq!(export_limit(RESERVE + MIN_REMAINING, 1), None);
        assert_eq!(export_limit(RESERVE + BATCH, 123), Some(BATCH - 123));
    }
}
