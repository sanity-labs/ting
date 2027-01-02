//! Offline searches and Decision scores use the same guide identifiers and output.
//! Search every topic, even when the caller's short index omits it.
use super::{TOPICS, Topic};
use serde_json::json;
use std::fmt::Write;

#[derive(clap::Args)]
pub struct Lookup {
    /// List every guide, including topics outside the short index
    #[arg(long, conflicts_with = "find")]
    pub list: bool,
    /// Search all guides offline and read the best match
    #[arg(long, value_name="WORDS", value_parser=query)]
    pub find: Option<String>,
}

pub fn query(text: &str) -> Result<String, String> {
    if text.trim().is_empty() || text.len() > 2048 {
        return Err("Supply a nonblank guide query up to 2048 bytes".into());
    }
    Ok(text.to_owned())
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
}

pub fn offline(query: &str, json: bool) -> String {
    let query = query.trim().to_lowercase();
    let mut terms: Vec<_> = words(&query).collect();
    terms.sort_unstable();
    terms.dedup();
    let mut weights = vec![vec![0u8; terms.len()]; TOPICS.len()];
    let mut frequency = vec![0usize; terms.len()];
    let mut scores = vec![0.; TOPICS.len()];
    for (index, &topic) in TOPICS.iter().enumerate() {
        let text = topic.markdown().to_lowercase();
        // Count a term once at its strongest location. Long reference pages
        // should not outrank a short recipe by repeating a command name.
        for line in text.lines().chain([topic.name()]) {
            let boost = if line.starts_with("# ") || line == topic.name() {
                6
            } else if line.starts_with("## ") {
                3
            } else {
                1
            };
            for word in words(line) {
                if let Ok(i) = terms.binary_search(&word) {
                    let w = &mut weights[index][i];
                    if *w == 0 {
                        frequency[i] += 1;
                    }
                    *w = (*w).max(boost);
                }
            }
        }
        if text.contains(&query) {
            scores[index] += 4.;
        }
        if topic.name() == query {
            scores[index] += 20.;
        }
    }
    // Inverse document frequency downweights words common to most guides.
    let idf: Vec<_> = frequency
        .iter()
        .map(|&n| ((TOPICS.len() + 1) as f64 / (n + 1) as f64).ln())
        .collect();
    let mut matches = Vec::new();
    for (i, &topic) in TOPICS.iter().enumerate() {
        let score = scores[i]
            + weights[i]
                .iter()
                .zip(&idf)
                .map(|(&w, idf)| f64::from(w) * idf)
                .sum::<f64>();
        if score > 0. {
            matches.push((topic, score));
        }
    }
    render(matches, false, json)
}

pub fn render(mut hits: Vec<(Topic, f64)>, decision: bool, json: bool) -> String {
    hits.sort_by(|a, b| b.1.total_cmp(&a.1));
    if json {
        let items: Vec<_> = hits
            .iter()
            .enumerate()
            .map(|(i, (topic, score))| {
                let mut v = if i == 0 {
                    topic.document()
                } else {
                    topic.summary()
                };
                v[if decision { "relevance" } else { "score" }] = json!(score);
                v
            })
            .collect();
        return format!("{}\n", json!({"items":items}));
    }
    let Some(&(best, _)) = hits.first() else {
        return "No matching guide. Run ting skill to list topics or try fewer words.\n".into();
    };
    let mut out = String::new();
    for (topic, score) in hits.iter().take(4) {
        if decision {
            let _ = write!(out, "{score:.3}  ");
        }
        let _ = writeln!(out, "{}  {}", topic.name(), topic.title());
    }
    out.push('\n');
    out.push_str(best.markdown());
    out
}
