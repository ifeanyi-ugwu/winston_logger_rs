//! Deciding whether two loggers differ.

/// The smallest relative difference worth reporting.
pub const MIN_DIFFERENCE: f64 = 0.05;

/// Below this, [`median_interval`] has no 95% interval to give.
pub const MIN_ROUNDS: u32 = 6;

pub fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    }
}

/// The narrowest pair of order statistics that covers the true median at least
/// 95% of the time, assuming nothing about the distribution. `None` below six
/// samples, where even the full range covers less than that.
pub fn median_interval(values: &[f64]) -> Option<(f64, f64)> {
    let n = values.len();
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);

    // P(fewer than k samples below the median) for Binomial(n, 1/2).
    let mut term = 0.5_f64.powi(n as i32);
    let mut tail = 0.0;
    let mut k = 0;
    while k < n / 2 && tail + term <= 0.025 {
        tail += term;
        term *= (n - k) as f64 / (k + 1) as f64;
        k += 1;
    }
    (k > 0).then(|| (sorted[k - 1], sorted[n - k]))
}

/// How fast each round ran: the median, over every series, of that round's rate
/// relative to the series' own median. Each series is indexed by round.
pub fn round_speeds(series: &[Vec<f64>]) -> Vec<f64> {
    let Some(rounds) = series.iter().map(Vec::len).min() else {
        return Vec::new();
    };
    let medians: Vec<f64> = series.iter().map(|rates| median(rates)).collect();
    (0..rounds)
        .map(|round| {
            let relative: Vec<f64> = series
                .iter()
                .zip(&medians)
                .map(|(rates, middle)| rates[round] / middle)
                .collect();
            median(&relative)
        })
        .collect()
}

/// One logger's rate relative to another's, taken round by round so that what
/// slowed a whole round cancels.
#[derive(Debug)]
pub struct Comparison {
    pub ratio: f64,
    pub interval: Option<(f64, f64)>,
}

impl Comparison {
    /// `ours` and `theirs` are indexed by round and have equal length.
    pub fn new(ours: &[f64], theirs: &[f64]) -> Self {
        let ratios: Vec<f64> = ours.iter().zip(theirs).map(|(a, b)| a / b).collect();
        Self {
            ratio: median(&ratios),
            interval: median_interval(&ratios),
        }
    }

    /// The interval excludes 1 and the difference reaches `threshold`.
    pub fn differs(&self, threshold: f64) -> bool {
        self.interval.is_some_and(|(low, high)| {
            (low > 1.0 || high < 1.0) && (self.ratio - 1.0).abs() >= threshold
        })
    }
}

/// Groups loggers, given as `(name, rates by round)`, into tiers. The fastest
/// opens a tier and everything not distinguishable from it joins. Names within
/// a tier are alphabetical.
pub fn tiers<'a>(loggers: &[(&'a str, Vec<f64>)], threshold: f64) -> Vec<Vec<&'a str>> {
    let mut remaining: Vec<&(&str, Vec<f64>)> = loggers.iter().collect();
    remaining.sort_by(|a, b| median(&b.1).total_cmp(&median(&a.1)));

    let mut tiers = Vec::new();
    while let Some(leader) = remaining.first().copied() {
        let (mut tier, rest): (Vec<_>, Vec<_>) = remaining.into_iter().partition(|other| {
            std::ptr::eq(*other, leader) || !Comparison::new(&other.1, &leader.1).differs(threshold)
        });
        tier.sort_by_key(|logger| logger.0);
        tiers.push(tier.into_iter().map(|logger| logger.0).collect());
        remaining = rest;
    }
    tiers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_drops_the_extremes_of_ten_samples() {
        let values: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(median_interval(&values), Some((2.0, 9.0)));
    }

    #[test]
    fn six_samples_give_the_full_range_and_five_give_nothing() {
        assert_eq!(
            median_interval(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
            Some((1.0, 6.0))
        );
        assert_eq!(median_interval(&[1.0, 2.0, 3.0, 4.0, 5.0]), None);
    }

    #[test]
    fn a_consistent_but_small_gap_is_not_a_difference() {
        let theirs = vec![100.0; 10];
        let ours = vec![103.0; 10];
        assert!(!Comparison::new(&ours, &theirs).differs(MIN_DIFFERENCE));
    }

    #[test]
    fn a_large_gap_that_changes_sign_is_not_a_difference() {
        let theirs = vec![100.0; 10];
        let ours = [
            60.0, 60.0, 60.0, 140.0, 140.0, 140.0, 140.0, 140.0, 140.0, 60.0,
        ];
        assert!(!Comparison::new(&ours, &theirs).differs(MIN_DIFFERENCE));
    }

    #[test]
    fn a_round_that_slowed_every_logger_stands_out() {
        let series = [vec![50.0, 100.0, 100.0], vec![200.0, 400.0, 400.0]];
        assert_eq!(round_speeds(&series), vec![0.5, 1.0, 1.0]);
    }

    #[test]
    fn rounds_are_compared_in_pairs() {
        // Each round runs at its own speed, and ours is 10% faster in all.
        let theirs: Vec<f64> = (1..=10).map(|round| f64::from(round) * 100.0).collect();
        let ours: Vec<f64> = theirs.iter().map(|rate| rate * 1.1).collect();
        assert!(Comparison::new(&ours, &theirs).differs(MIN_DIFFERENCE));
    }

    #[test]
    fn indistinguishable_loggers_share_a_tier_in_name_order() {
        let loggers = [
            ("slow", vec![50.0; 10]),
            ("zed", vec![101.0; 10]),
            ("abe", vec![100.0; 10]),
        ];
        assert_eq!(
            tiers(&loggers, MIN_DIFFERENCE),
            vec![vec!["abe", "zed"], vec!["slow"]]
        );
    }
}
