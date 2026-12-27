//! Cold pull times, and the bookkeeping that removes the images the harness added.
use std::cell::RefCell;
use std::rc::Rc;

use crate::cmd::{BenchError, DEFAULT_TIMEOUT, PULL_TIMEOUT};
use crate::engine::{Engine, EngineKind};
use crate::scenarios::{Measurement, Opts, Scenario};

pub struct Pull {
    added: AddedImages,
}

impl Pull {
    pub fn new(added: AddedImages) -> Self {
        Pull { added }
    }
}

impl Scenario for Pull {
    fn name(&self) -> &'static str {
        "pull"
    }

    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        let mut measurements = Vec::new();
        for image in &opts.pull_images {
            let reference = normalize(image);
            if is_present(engine, &reference)? {
                if !opts.replace_present {
                    eprintln!(
                        "warning: {reference} is already on {}; skipping its cold pull (see --replace-present-images)",
                        engine.name()
                    );
                    continue;
                }
                engine.cmd(&["rmi", "-f", &reference], DEFAULT_TIMEOUT)?;
            } else {
                self.added.register(engine, &reference);
            }
            let (elapsed, _) = engine.cmd_timed(&["pull", &reference], PULL_TIMEOUT)?;
            measurements.push(Measurement {
                metric: format!("cold pull {image}"),
                unit: "s",
                value: elapsed.as_secs_f64(),
            });
        }
        Ok(measurements)
    }
}

/// Images that were absent before the harness pulled them. They are removed when the last clone is
/// dropped.
#[derive(Clone, Default)]
pub struct AddedImages(Rc<RefCell<Added>>);

#[derive(Default)]
struct Added(Vec<(Engine, String)>);

impl AddedImages {
    /// Call before pulling: a failed or timed-out pull may still have stored the image.
    pub fn register(&self, engine: &Engine, reference: &str) {
        let images = &mut self.0.borrow_mut().0;
        if !images.iter().any(|(e, r)| e.kind == engine.kind && r == reference) {
            images.push((engine.clone(), reference.to_owned()));
        }
    }
}

impl Drop for Added {
    fn drop(&mut self) {
        for (engine, reference) in &self.0 {
            // Without `-f`, so an image something else started to use stays.
            if let Err(e) = engine.cmd(&["rmi", reference], DEFAULT_TIMEOUT) {
                eprintln!("warning: could not remove {reference} from {}: {e}", engine.name());
            }
        }
    }
}

/// The familiar form both CLIs list: no Docker Hub prefix, and an explicit tag.
pub fn normalize(image: &str) -> String {
    let name = image.strip_prefix("docker.io/").or_else(|| image.strip_prefix("index.docker.io/")).unwrap_or(image);
    let name = name.strip_prefix("library/").unwrap_or(name);
    let last = name.rsplit('/').next().unwrap_or(name);
    if last.contains(':') || name.contains('@') { name.to_owned() } else { format!("{name}:latest") }
}

/// Whether the engine holds the (normalized) reference. An error never counts as absent.
pub fn is_present(engine: &Engine, reference: &str) -> Result<bool, BenchError> {
    match engine.kind {
        EngineKind::Docker => {
            let output = engine.cmd(&["images", "-q", reference], DEFAULT_TIMEOUT)?;
            Ok(!output.stdout.trim_ascii().is_empty())
        }
        EngineKind::Tug => Ok(tug_size(engine, reference)?.is_some()),
    }
}

/// The SIZE cell of the `tug images` row for `reference`; `None` if it is not listed. `tug images`
/// takes no reference argument, so the whole table is searched.
pub fn tug_size(engine: &Engine, reference: &str) -> Result<Option<String>, BenchError> {
    if reference.contains('@') {
        return Err(BenchError::Unexpected(format!("digest references are not supported with tug: {reference}")));
    }
    let output = engine.cmd(&["images"], DEFAULT_TIMEOUT)?;
    Ok(find_size(&String::from_utf8_lossy(&output.stdout), reference))
}

/// Rows are `REPOSITORY TAG IMAGE-ID CREATED... SIZE`; only CREATED contains spaces.
fn find_size(table: &str, reference: &str) -> Option<String> {
    table.lines().skip(1).find_map(|line| {
        let mut columns = line.split_whitespace();
        let (repository, tag) = (columns.next()?, columns.next()?);
        let size = columns.next_back()?;
        (format!("{repository}:{tag}") == reference).then(|| size.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenarios::testing::FakeEngine;

    #[test]
    fn references_are_normalized() {
        assert_eq!(normalize("nginx"), "nginx:latest");
        assert_eq!(normalize("docker.io/library/python:3-slim"), "python:3-slim");
        assert_eq!(normalize("localhost:5000/a"), "localhost:5000/a:latest");
    }

    #[test]
    fn finds_the_size_of_a_listed_image() {
        let table = "REPOSITORY   TAG      IMAGE ID       CREATED       SIZE\n\
                     nginx        latest   0123456789ab   3 weeks ago   192MB\n\
                     python       3-slim   ba9876543210   N/A           1.2GB\n";
        assert_eq!(find_size(table, "nginx:latest").as_deref(), Some("192MB"));
        assert_eq!(find_size(table, "python:3-slim").as_deref(), Some("1.2GB"));
        assert_eq!(find_size(table, "nginx:1"), None);
    }

    #[test]
    fn pull_removes_only_the_images_it_added() {
        // `old` is listed, `new` is not.
        let fake = FakeEngine::with_script(
            "pull",
            r#"[ "$1" != images ] || echo "REPOSITORY TAG ID N/A 1MB
old latest ID N/A 1MB""#,
        );
        let added = AddedImages::default();
        let pull = Pull::new(added.clone());
        let opts = Opts {
            runs: 1,
            containers: 1,
            image: "img".to_owned(),
            pull_images: vec!["old".to_owned(), "new".to_owned()],
            replace_present: true,
            tug_root: Default::default(),
        };
        let measurements = pull.run(&fake.engine, &opts).unwrap();
        assert_eq!(measurements.len(), 2);
        drop((pull, added));
        assert_eq!(
            std::fs::read_to_string(&fake.log).unwrap(),
            "images\nrmi -f old:latest\npull old:latest\nimages\npull new:latest\nrmi new:latest\n"
        );
    }

    #[test]
    fn pull_skips_present_images_by_default() {
        let fake = FakeEngine::with_script(
            "pull-skip",
            r#"[ "$1" != images ] || echo "REPOSITORY TAG ID N/A 1MB
old latest ID N/A 1MB""#,
        );
        let added = AddedImages::default();
        let pull = Pull::new(added.clone());
        let opts = Opts {
            runs: 1,
            containers: 1,
            image: "img".to_owned(),
            pull_images: vec!["old".to_owned()],
            replace_present: false,
            tug_root: Default::default(),
        };
        assert!(pull.run(&fake.engine, &opts).unwrap().is_empty());
        drop((pull, added));
        assert_eq!(std::fs::read_to_string(&fake.log).unwrap(), "images\n");
    }
}
