//! Small, dependency-free data parallelism for the history replay.
//!
//! Results always come back in input order, so a caller that folds them
//! sequentially produces the same output whatever the thread count.

/// Maps `items` through `f` on every available core, returning the results
/// in input order. Workers pull the next item from a shared counter, so a
/// few expensive items do not leave the other workers idle; each worker
/// owns one `init()` state (a cache) that `f` may use across its items.
pub fn parallel_map_with<T, S, R>(
    items: Vec<T>,
    init: impl Fn() -> S + Sync,
    f: impl Fn(&mut S, T) -> R + Sync,
) -> Vec<R>
where
    T: Send,
    R: Send,
{
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(items.len());
    if threads <= 1 {
        let mut state = init();
        return items.into_iter().map(|item| f(&mut state, item)).collect();
    }
    let count = items.len();
    let slots: Vec<Mutex<Option<T>>> = items
        .into_iter()
        .map(|item| Mutex::new(Some(item)))
        .collect();
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut state = init();
                    let mut out = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= count {
                            break;
                        }
                        let item = slots[index]
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        if let Some(item) = item {
                            out.push((index, f(&mut state, item)));
                        }
                    }
                    out
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })
            .collect()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::parallel_map_with;

    #[test]
    fn results_keep_input_order() {
        let items: Vec<u64> = (0..1000).collect();
        let out = parallel_map_with(items.clone(), || (), |(), x| x * 3);
        assert_eq!(out, items.iter().map(|x| x * 3).collect::<Vec<_>>());
    }

    #[test]
    fn empty_and_single_inputs() {
        let none: Vec<u8> = parallel_map_with(Vec::<u8>::new(), || (), |(), x| x);
        assert!(none.is_empty());
        assert_eq!(parallel_map_with(vec![7_u8], || (), |(), x| x + 1), vec![8]);
    }

    #[test]
    fn uneven_item_costs_still_come_back_in_order() {
        // A few slow items must not reorder or drop results.
        let items: Vec<u64> = (0..64).collect();
        let out = parallel_map_with(
            items,
            || 0_u64,
            |seen, x| {
                *seen += 1;
                if x % 16 == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                x
            },
        );
        assert_eq!(out, (0..64).collect::<Vec<_>>());
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn a_worker_panic_propagates() {
        let _ = parallel_map_with(
            (0..32).collect::<Vec<u32>>(),
            || (),
            |(), x| {
                assert!(x != 17, "boom");
                x
            },
        );
    }
}
