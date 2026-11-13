//! Intelligence scores the `aa_scores` plugin caches from Artificial Analysis,
//! so a picker row can quote one instead of a tier word.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer};
use serde_json::Value as JsonValue;

use crate::StorageError;
use crate::paths::state_dir;

const CACHE_NAME: &str = "aa_scores.json";

#[derive(Debug, Deserialize)]
struct CacheFile {
    scores: HashMap<String, f64>,
    #[serde(default, deserialize_with = "deserialize_estimated")]
    estimated: HashSet<String>,
}

/// The plugin encodes an empty Lua table as `{}` rather than the `[]` a
/// `HashSet` expects, so accept either shape: an array of slugs, or the empty
/// object that always stands in for it now the leaderboard dropped the flag.
fn deserialize_estimated<'de, D>(de: D) -> Result<HashSet<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match JsonValue::deserialize(de)? {
        JsonValue::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => HashSet::new(),
    })
}

/// Scores for the models Artificial Analysis tracks, keyed by slug.
#[derive(Debug, Default)]
pub struct AaScores {
    scores: HashMap<String, f64>,
    estimated: HashSet<String>,
}

impl AaScores {
    /// Reads the plugin's cache. A missing or unreadable file scores nothing:
    /// the picker simply shows no score until the plugin writes one.
    pub fn load() -> Self {
        let Ok(dir) = state_dir() else {
            return Self::default();
        };
        std::fs::read_to_string(dir.join(CACHE_NAME))
            .ok()
            .and_then(|text| Self::parse(&text).ok())
            .unwrap_or_default()
    }

    pub fn parse(text: &str) -> Result<Self, StorageError> {
        let file: CacheFile = serde_json::from_str(text)?;
        Ok(Self {
            scores: file
                .scores
                .into_iter()
                .map(|(slug, score)| (canonical(&slug), score))
                .collect(),
            estimated: file.estimated.into_iter().map(|s| canonical(&s)).collect(),
        })
    }

    /// The index for {model_id} and whether Artificial Analysis estimated it.
    /// A slug can differ from the id in either direction at a dash boundary:
    /// an effort variant (`gemini-3.8-flash-high` -> `gemini-3-8-flash`) drops
    /// a suffix, while a maker-prefixed slug (`tencent-hy4` -> `hy4`) adds one.
    pub fn score(&self, model_id: &str) -> Option<(f64, bool)> {
        let id = canonical(model_id);
        let answer = |slug: &str| {
            self.scores
                .get(slug)
                .map(|&value| (value, self.estimated.contains(slug)))
        };
        if let Some(found) = answer(&id) {
            return Some(found);
        }
        if let Some(slug) = self
            .scores
            .keys()
            .filter(|slug| is_dash_prefix(&id, slug.as_str()))
            .max_by_key(|slug| slug.len())
        {
            return answer(slug);
        }
        let slug = self
            .scores
            .keys()
            .filter(|slug| is_dash_suffix(slug.as_str(), &id))
            .min_by(|a, b| a.len().cmp(&b.len()).then(a.cmp(b)))?;
        answer(slug)
    }
}

/// Slugs are lowercase and dashed already, so this only normalises the ids
/// maki spells differently: a dotted version, an underscore, or the path a
/// local model is filed under.
fn canonical(id: &str) -> String {
    id.rsplit('/')
        .next()
        .unwrap_or(id)
        .to_lowercase()
        .replace(['.', '_'], "-")
}

fn is_dash_prefix(long: &str, short: &str) -> bool {
    long.len() > short.len() && long.starts_with(short) && long.as_bytes()[short.len()] == b'-'
}

fn is_dash_suffix(long: &str, short: &str) -> bool {
    long.len() > short.len()
        && long.ends_with(short)
        && long.as_bytes()[long.len() - short.len() - 1] == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    const CACHE: &str = r#"{"scores":{"glm-5-3":44.8,"glm-5":27.9,"gemini-3-8-flash":40.9,"tencent-hy4":34.6,"nvidia-nemotron-3-ultra-550b-a55b":11.8},"estimated":["glm-5-3","glm-5"]}"#;

    #[test]
    fn exact_slug_answers_with_its_estimated_flag() {
        let scores = AaScores::parse(CACHE).unwrap();
        assert_eq!(scores.score("glm-5.3"), Some((44.8, true)));
        assert_eq!(scores.score("gemini-3.8-flash"), Some((40.9, false)));
    }

    #[test]
    fn a_longer_id_falls_back_to_its_base_model() {
        let scores = AaScores::parse(CACHE).unwrap();
        assert_eq!(
            scores.score("gemini-3.8-flash-high"),
            Some((40.9, false)),
            "an effort variant should quote the measured base model"
        );
    }

    #[test]
    fn a_local_model_matches_by_file_name() {
        let scores = AaScores::parse(CACHE).unwrap();
        assert_eq!(scores.score("/models/GLM-5.3.gguf"), Some((44.8, true)));
    }

    #[test]
    fn an_unknown_model_scores_nothing() {
        let scores = AaScores::parse(CACHE).unwrap();
        assert_eq!(scores.score("deepseek-v4-pro"), None);
        assert_eq!(
            scores.score("glm-50"),
            None,
            "a prefix needs a dash after it"
        );
    }

    #[test]
    fn an_empty_estimated_object_keeps_the_scores() {
        // maki.json.encode turns Lua's empty `estimated = {}` into `{}`, not `[]`.
        let cache = r#"{"scores":{"glm-5-3":44.8},"estimated":{}}"#;
        let scores = AaScores::parse(cache).unwrap();
        assert_eq!(scores.score("glm-5.3"), Some((44.8, false)));
    }

    #[test]
    fn a_broken_cache_is_an_error_not_a_panic() {
        assert!(AaScores::parse("not json").is_err());
    }

    #[test_case("tencent-token-plan/hy4", 34.6 ; "hy4_drops_the_maker_prefix")]
    #[test_case("openrouter/nvidia/nemotron-3-ultra-550b-a55b", 11.8 ; "openrouter_drops_the_nvidia_prefix")]
    fn a_maker_prefixed_slug_scores_the_bare_id(model_id: &str, expected: f64) {
        let scores = AaScores::parse(CACHE).unwrap();
        assert_eq!(scores.score(model_id), Some((expected, false)));
    }

    #[test]
    fn a_suffix_match_keeps_the_slugs_estimated_flag() {
        let scores =
            AaScores::parse(r#"{"scores":{"tencent-hy4":34.6},"estimated":["tencent-hy4"]}"#)
                .unwrap();
        assert_eq!(scores.score("hy4"), Some((34.6, true)));
    }

    #[test]
    fn a_suffix_must_land_on_a_dash_boundary() {
        let scores = AaScores::parse(r#"{"scores":{"solar-pro4":14.2},"estimated":[]}"#).unwrap();
        assert_eq!(scores.score("ro4"), None);
        assert_eq!(scores.score("pro4"), Some((14.2, false)));
    }

    #[test]
    fn overlapping_maker_prefixes_pick_the_shortest_slug() {
        let scores =
            AaScores::parse(r#"{"scores":{"a-hy4":10.0,"bb-hy4":20.0},"estimated":[]}"#).unwrap();
        assert_eq!(scores.score("hy4"), Some((10.0, false)));
    }
}
