use std::collections::BTreeMap;

use rand::{Rng, SeedableRng, rngs::StdRng};

use super::*;

fn id(number: usize) -> Arc<str> {
    Arc::from(format!("codegraph:v1:{number:04}"))
}

#[test]
fn a_text_is_the_path_the_name_and_the_body() {
    let text =
        |kind, test, summary| embeddable_text(kind, test, Some("src/a.rs"), Some("retry"), summary);
    assert_eq!(
        text(
            Some("function"),
            false,
            "Function retry\nSource:\nfn retry() {}"
        )
        .as_deref(),
        Some("src/a.rs\nretry\nfn retry() {}")
    );
    assert_eq!(
        text(Some("function"), false, "no body").as_deref(),
        Some("src/a.rs\nretry\nno body")
    );
    assert!(text(Some("function"), true, "a helper of tests").is_none());
    for kind in LEFT_OUT {
        assert!(text(Some(kind), false, "body").is_none(), "{kind}");
    }
    assert!(embeddable_text(None, false, None, None, " ").is_none());
}

/// The index against a map of plain vectors, through random writes.
#[test]
fn the_ranking_is_the_one_of_the_plain_vectors() {
    const WIDTH: usize = 24;
    let mut rng = StdRng::seed_from_u64(7);
    let mut index = VectorIndex::default();
    let mut plain: BTreeMap<Arc<str>, Vec<f32>> = BTreeMap::new();
    let vector =
        |rng: &mut StdRng| -> Vec<f32> { (0..WIDTH).map(|_| rng.gen_range(-3.0..3.0)).collect() };
    for step in 0..2_000 {
        let id = id(rng.gen_range(0..120));
        if rng.gen_bool(0.3) {
            index.remove(&id);
            plain.remove(&id);
        } else {
            let made = vector(&mut rng);
            index.put(&id, &made);
            plain.insert(id, made);
        }
        assert_eq!(index.len(), plain.len());
        if step % 50 != 0 {
            continue;
        }
        let query = vector(&mut rng);
        let length = |v: &[f32]| v.iter().map(|v| v * v).sum::<f32>().sqrt();
        let expected: BTreeMap<&str, f32> = plain
            .iter()
            .map(|(id, v)| {
                let dot: f32 = v.iter().zip(&query).map(|(a, b)| a * b).sum();
                (&**id, dot / (length(v) * length(&query)))
            })
            .collect();
        let ranked = index.rank(&query, plain.len());
        assert_eq!(ranked.len(), plain.len());
        assert!(ranked.windows(2).all(|pair| pair[0].score >= pair[1].score));
        for hit in &ranked {
            // One byte per dimension costs a little precision.
            assert!((hit.score - expected[&*hit.id]).abs() < 0.02, "{hit:?}");
        }
        assert_eq!(index.rank(&query, 5), ranked[..ranked.len().min(5)]);
    }
}

#[test]
fn equal_scores_come_in_the_order_of_the_ids() {
    let order = |ids: [usize; 4]| {
        let mut index = VectorIndex::default();
        for number in ids {
            index.put(&id(number), &[1.0, 2.0]);
        }
        let hits = index.rank(&[2.0, 4.0], 3);
        hits.into_iter().map(|hit| hit.id).collect::<Vec<_>>()
    };
    assert_eq!(order([3, 1, 4, 2]), [id(1), id(2), id(3)]);
    assert_eq!(order([4, 3, 2, 1]), [id(1), id(2), id(3)]);
}

#[test]
fn a_vector_that_points_nowhere_is_not_kept() {
    let mut index = VectorIndex::default();
    index.put(&id(1), &[1.0, 0.0]);
    for bad in [
        &[0.0, 0.0][..],
        &[f32::NAN, 1.0],
        &[f32::INFINITY, 1.0],
        &[1.0],
    ] {
        index.put(&id(2), &[0.0, 1.0]);
        index.put(&id(2), bad);
        assert_eq!(index.len(), 1, "{bad:?}");
    }
    assert!(index.rank(&[0.0, 0.0], 5).is_empty());
    assert!(index.rank(&[1.0], 5).is_empty());
    assert!(index.rank(&[1.0, 0.0], 0).is_empty());
    assert!(VectorIndex::default().rank(&[1.0], 5).is_empty());
    index.remove(&id(1));
    assert!(index.is_empty());
    // An empty index takes the width of the next model.
    index.put(&id(3), &[1.0, 1.0, 1.0]);
    assert_eq!(index.rank(&[1.0, 1.0, 1.0], 1).len(), 1);
}

/// Another process empties the reference to the revision for a moment after
/// each file that it downloads.
#[cfg(feature = "embeddings")]
#[test]
fn the_weights_are_found_while_the_reference_is_written() {
    let snapshots = tempfile::tempdir().unwrap();
    assert_eq!(local::weights_in(snapshots.path(), None), None);
    let weights = |revision: &str| snapshots.path().join(revision).join("model.safetensors");
    std::fs::create_dir(snapshots.path().join("one")).unwrap();
    assert_eq!(
        local::weights_in(snapshots.path(), None),
        Some(weights("one"))
    );
    std::fs::create_dir(snapshots.path().join("two")).unwrap();
    assert_eq!(local::weights_in(snapshots.path(), None), None);
    let two = Some("two".to_owned());
    assert_eq!(
        local::weights_in(snapshots.path(), two),
        Some(weights("two"))
    );
}
