//! Statistics shared by the paper tests.

/// 95 % bootstrap interval of a total, resampling its independent parts
/// (one value per match). `None` with fewer than two parts.
pub fn bootstrap_total(parts: &[f64], rounds: usize, seed: u64) -> Option<(f64, f64)> {
    if parts.len() < 2 {
        return None;
    }
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut totals: Vec<f64> = (0..rounds)
        .map(|_| {
            (0..parts.len())
                .map(|_| parts[rng.usize(..parts.len())])
                .sum()
        })
        .collect();
    totals.sort_by(f64::total_cmp);
    let at = |q: f64| totals[((rounds - 1) as f64 * q).round() as usize];
    Some((at(0.025), at(0.975)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_surrounds_the_total() {
        let parts: Vec<f64> = (0..50)
            .map(|i| if i % 5 == 0 { -4.0 } else { 3.0 })
            .collect();
        let total: f64 = parts.iter().sum();
        let (low, high) = bootstrap_total(&parts, 2_000, 1).unwrap();
        assert!(low < total && total < high);
        assert!(low > 0.0, "{low}");
        assert_eq!(bootstrap_total(&[1.0], 100, 1), None);
    }
}
