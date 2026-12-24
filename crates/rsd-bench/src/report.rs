//! Result rows and their Markdown rendering.
use std::collections::BTreeMap;

use serde::Serialize;

use crate::scenarios::Measurement;

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub scenario: String,
    pub metric: String,
    pub unit: &'static str,
    /// Keyed by engine name; a missing or `None` entry renders as `n/a`.
    pub values: BTreeMap<&'static str, Option<f64>>,
}

/// File one engine's measurements into the rows keyed by (scenario, metric), keeping first-seen order.
pub fn merge(rows: &mut Vec<Row>, scenario: &str, engine: &'static str, measurements: Vec<Measurement>) {
    for m in measurements {
        let found = rows.iter().position(|r| r.scenario == scenario && r.metric == m.metric);
        let index = found.unwrap_or_else(|| {
            rows.push(Row { scenario: scenario.to_owned(), metric: m.metric, unit: m.unit, values: BTreeMap::new() });
            rows.len() - 1
        });
        rows[index].values.insert(engine, Some(m.value));
    }
}

/// A GitHub table with one column per engine. The unit follows the metric name.
pub fn markdown(rows: &[Row], engines: &[&str]) -> String {
    let mut out = String::from("| Scenario | Metric |");
    for engine in engines {
        out.push_str(&format!(" {engine} |"));
    }
    out.push_str("\n|---|---|");
    out.push_str(&"---:|".repeat(engines.len()));
    out.push('\n');
    for row in rows {
        let metric = if row.unit.is_empty() { row.metric.clone() } else { format!("{} ({})", row.metric, row.unit) };
        out.push_str(&format!("| {} | {} |", cell(&row.scenario), cell(&metric)));
        for engine in engines {
            let value = row.values.get(engine).copied().flatten().filter(|v| v.is_finite());
            out.push_str(&format!(" {} |", value.map_or_else(|| "n/a".to_owned(), number)));
        }
        out.push('\n');
    }
    out
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// At most two decimals, without trailing zeros.
fn number(value: f64) -> String {
    let fixed = format!("{value:.2}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" { "0".to_owned() } else { trimmed.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measurement(metric: &str, value: f64) -> Measurement {
        Measurement { metric: metric.to_owned(), unit: "ms", value }
    }

    #[test]
    fn markdown_renders_na_and_trims_decimals() {
        let mut rows = Vec::new();
        merge(&mut rows, "run", "rsd", vec![measurement("p50", 12.0), measurement("p95", 3.456)]);
        merge(&mut rows, "run", "docker", vec![measurement("p50", 100.5)]);
        assert_eq!(
            markdown(&rows, &["rsd", "docker"]),
            "| Scenario | Metric | rsd | docker |\n\
             |---|---|---:|---:|\n\
             | run | p50 (ms) | 12 | 100.5 |\n\
             | run | p95 (ms) | 3.46 | n/a |\n"
        );
        merge(&mut rows, "disk", "rsd", vec![measurement("du", f64::NAN)]);
        assert!(markdown(&rows, &["rsd"]).ends_with("| disk | du (ms) | n/a |\n"));
        assert_eq!(number(-0.001), "0");
        assert_eq!(number(100.0), "100");
    }
}
