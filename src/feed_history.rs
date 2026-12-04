//! Bounded recommendation history. Never evict the current item or its next item.

use std::collections::HashSet;

pub const MAX_FEED_ITEMS: usize = 300;
const KEEP_PREVIOUS: usize = 100;

/// Returns the number evicted from the front, for the absolute feed counter.
/// The snapshot/standby players own their URLs/textures, not indices into this list.
pub fn trim<T>(
    items: &mut Vec<T>,
    index: &mut usize,
    seen_ids: &mut HashSet<String>,
    id: impl Fn(&T) -> &str,
) -> usize {
    if items.len() <= MAX_FEED_ITEMS {
        return 0;
    }
    let remove = index.saturating_sub(KEEP_PREVIOUS);
    if remove > 0 {
        items.drain(..remove);
        *index -= remove;
    }
    // Defensive bound if a page is unusually large or playback has not advanced.
    items.truncate(MAX_FEED_ITEMS);
    items.shrink_to(MAX_FEED_ITEMS);
    *seen_ids = items
        .iter()
        .map(id)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    remove
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(len: usize, current: usize) {
        let mut items: Vec<String> = (0..len).map(|i| i.to_string()).collect();
        let mut seen: HashSet<String> = items.iter().cloned().collect();
        let mut index = current;
        let removed = trim(&mut items, &mut index, &mut seen, String::as_str);
        assert!(items.len() <= MAX_FEED_ITEMS);
        assert_eq!(seen.len(), items.len());
        assert_eq!(items[index], current.to_string());
        assert_eq!(index + removed, current);
        if current + 1 < len {
            assert_eq!(items[index + 1], (current + 1).to_string());
        }
    }

    #[test]
    fn trimming_preserves_current_and_next_and_rebases_index() {
        check(320, 290);
        check(320, 319);
        check(320, 150);
        check(320, 0);
        check(20, 10);
    }

    #[test]
    fn many_pages_remain_bounded() {
        let mut items = vec!["0".to_owned()];
        let mut seen: HashSet<String> = items.iter().cloned().collect();
        let mut index = 0;
        let mut offset = 0;
        for n in 1..10_000 {
            items.push(n.to_string());
            seen.insert(n.to_string());
            index += 1;
            offset += trim(&mut items, &mut index, &mut seen, String::as_str);
            assert_eq!(items[index], n.to_string());
            assert_eq!(offset + index, n);
            assert!(seen.len() <= MAX_FEED_ITEMS);
        }
    }
}
