//! Query-time ranking only: no database, tokenizer loading, or network access.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type Candidate = (i64, f32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorField {
    Title,
    Body,
}
impl VectorField {
    pub fn name(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Body => "body",
        }
    }
}

/// Query settings do not affect index compatibility or require re-embedding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RankingConfig {
    /// Final result count when the request does not supply a limit.
    pub default_limit: usize,
    pub keyword_weight: f32,
    pub title_weight: f32,
    pub body_weight: f32,
    pub title_boost: f32,
    pub rrf_k: usize,
    /// Optional per-channel override; otherwise use max(20, 4 * limit).
    pub candidate_count: Option<usize>,
}
impl Default for RankingConfig {
    fn default() -> Self {
        Self {
            default_limit: 5,
            keyword_weight: 1.0,
            title_weight: 2.0,
            body_weight: 1.0,
            title_boost: 2.0,
            rrf_k: 60,
            candidate_count: None,
        }
    }
}
impl RankingConfig {
    pub fn validate(&self) -> Result<(), String> {
        let weights = [self.keyword_weight, self.title_weight, self.body_weight];
        if !(1..=50).contains(&self.default_limit)
            || weights.iter().any(|w| !w.is_finite() || *w < 0.0)
            || (self.title_weight == 0.0 && self.body_weight == 0.0)
            || self
                .candidate_count
                .is_some_and(|n| !(1..=200).contains(&n))
            || self.rrf_k == 0
            || !self.title_boost.is_finite()
            || self.title_boost <= 0.0
        {
            return Err("invalid retrieval limit, weights or RRF settings".into());
        }
        Ok(())
    }
    pub fn candidate_limit(&self, limit: usize) -> usize {
        self.candidate_count
            .unwrap_or_else(|| limit.saturating_mul(4).clamp(20, 200))
            .max(limit)
            .min(200)
    }
    /// Rank starts at one. Raw BM25 and cosine magnitudes are deliberately not added.
    pub fn fuse(
        &self,
        lists: &[(f32, Vec<Candidate>)],
        limit: usize,
    ) -> Result<Vec<Candidate>, String> {
        self.validate()?;
        let mut scores = BTreeMap::<i64, f64>::new();
        for (weight, candidates) in lists {
            if !weight.is_finite() || *weight < 0.0 {
                return Err("invalid channel weight".into());
            }
            let mut seen = BTreeSet::new();
            for (rank, (id, score)) in candidates.iter().enumerate() {
                if *id <= 0 || !score.is_finite() || !seen.insert(*id) {
                    return Err("invalid or duplicate channel candidate".into());
                }
                if *weight > 0.0 {
                    *scores.entry(*id).or_default() +=
                        f64::from(*weight) / (self.rrf_k as f64 + rank as f64 + 1.0);
                }
            }
        }
        let mut results: Vec<_> = scores.into_iter().collect();
        results.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
        Ok(results
            .into_iter()
            .take(limit)
            .map(|(id, s)| (id, s as f32))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rrf_combines_ranks_and_breaks_ties_by_identity() {
        let config = RankingConfig::default();
        let hits = config
            .fuse(
                &[
                    (1.0, vec![(2, 900.0), (1, 10.0)]),
                    (1.0, vec![(1, 0.9), (2, 0.8)]),
                ],
                5,
            )
            .unwrap();
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(hits[0].1, hits[1].1);
        assert_eq!(config.candidate_limit(50), 200);
        let custom = RankingConfig {
            candidate_count: Some(30),
            ..Default::default()
        };
        assert_eq!(custom.candidate_limit(5), 30);
        assert_eq!(custom.candidate_limit(50), 50);
        assert!(
            RankingConfig {
                candidate_count: Some(201),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn invalid_channels_fail_instead_of_hiding_bad_results() {
        let config = RankingConfig::default();
        assert!(config.fuse(&[(1.0, vec![(1, 0.9), (1, 0.8)])], 5).is_err());
        assert!(config.fuse(&[(1.0, vec![(1, f32::NAN)])], 5).is_err());
    }
}
