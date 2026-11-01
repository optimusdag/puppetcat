// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 PuppetCat contributors

//! The core wrapper an agent drives: one project open at a time, every edit
//! a `Command`, nothing here knowing MCP exists. The doctrine is
//! `puppetcat_host`'s own - no editing decision is made here, only session
//! lifecycle and the plumbing an agent needs that the window otherwise
//! provides for a human (seeing the result, waiting on an export).

use std::path::Path;
use std::sync::Mutex;

use puppetcat_host::{Slot, SlotLock};
use puppetcat_media::ReaderPool;
use puppetcat_project::Command;

mod batch;
mod layouts;
mod lifecycle;
mod speech;
pub use batch::{BatchPlan, BatchRangeArg, BatchRequest};
pub use layouts::{ApplyLayoutReport, ClipSelector, LayoutValues};
pub use lifecycle::{MoveOutputReport, RelinkEntry, RelinkReport};
pub use speech::{CaptionResult, VoiceRequest, VoiceResult};

use crate::export::{ExportJob, ExportStatus};
use crate::query::{self, TimelineSummary, ValidationReport};
use puppetcat_host::analysis::{self, AudioAnalysis};

/// What `apply_edit_plan` reports: enough to confirm a plan did what was
/// meant without re-reading the project.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditPlanResult {
    /// Whether the plan changed the live project.
    pub committed: bool,
    /// Echo of the request flag.
    pub dry_run: bool,
    /// Revision the plan was staged from.
    pub old_revision: u64,
    /// Revision after the call; unchanged for a dry run or no-op.
    pub new_revision: u64,
    /// One entry per operation, in order: the id it minted, if any.
    pub created_ids: Vec<Option<String>>,
    /// Client reference name to the id it resolved to.
    pub refs: std::collections::BTreeMap<String, String>,
    /// Net clips added to the active timeline.
    pub clips_delta: i64,
    /// Net markers added to the active timeline.
    pub markers_delta: i64,
    /// Net media items added to the bin.
    pub media_delta: i64,
    /// Active timeline length before, seconds.
    pub duration_before: f64,
    /// Active timeline length after, seconds.
    pub duration_after: f64,
    /// Validation of the staged result, when requested.
    pub validation: Option<ValidationReport>,
    /// What changed, by object: added, removed, or which fields moved
    /// (old -> new). Capped; see `diff_truncated`.
    pub diff: Vec<DiffEntry>,
    /// True when more changed than `diff` lists.
    pub diff_truncated: bool,
}

/// One changed object in an edit plan's diff.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEntry {
    /// `clip`, `marker`, `media` or `track`.
    pub object: &'static str,
    /// The object's id.
    pub id: String,
    /// `added`, `removed` or `changed`.
    pub change: &'static str,
    /// For `changed`: `field: old -> new`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
}

const DIFF_LIMIT: usize = 100;

fn diff_projects(
    before: &puppetcat_project::Project,
    after: &puppetcat_project::Project,
) -> (Vec<DiffEntry>, bool) {
    use serde_json::Value;
    fn index<T: serde::Serialize>(items: &[T], id: impl Fn(&T) -> &str) -> Vec<(String, Value)> {
        items
            .iter()
            .map(|item| {
                (
                    id(item).to_owned(),
                    serde_json::to_value(item).unwrap_or_default(),
                )
            })
            .collect()
    }
    fn compare(
        object: &'static str,
        before: Vec<(String, Value)>,
        after: Vec<(String, Value)>,
        out: &mut Vec<DiffEntry>,
    ) {
        for (id, old) in &before {
            match after.iter().find(|(other, _)| other == id) {
                None => out.push(DiffEntry {
                    object,
                    id: id.clone(),
                    change: "removed",
                    fields: vec![],
                }),
                Some((_, new)) if new != old => {
                    let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
                        continue;
                    };
                    let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
                    keys.sort();
                    keys.dedup();
                    let fields = keys
                        .into_iter()
                        .filter(|key| old.get(*key) != new.get(*key))
                        .map(|key| {
                            let show =
                                |v: Option<&Value>| v.map_or("none".to_owned(), |v| v.to_string());
                            format!("{key}: {} -> {}", show(old.get(key)), show(new.get(key)))
                        })
                        .collect();
                    out.push(DiffEntry {
                        object,
                        id: id.clone(),
                        change: "changed",
                        fields,
                    });
                }
                Some(_) => {}
            }
        }
        for (id, _) in &after {
            if !before.iter().any(|(other, _)| other == id) {
                out.push(DiffEntry {
                    object,
                    id: id.clone(),
                    change: "added",
                    fields: vec![],
                });
            }
        }
    }
    let (old, new) = (before.active(), after.active());
    let mut out = Vec::new();
    compare(
        "clip",
        index(&old.clips, |c| &c.id),
        index(&new.clips, |c| &c.id),
        &mut out,
    );
    compare(
        "marker",
        index(&old.markers, |m| &m.id),
        index(&new.markers, |m| &m.id),
        &mut out,
    );
    compare(
        "track",
        index(&old.tracks, |t| &t.id),
        index(&new.tracks, |t| &t.id),
        &mut out,
    );
    compare(
        "media",
        index(&before.media, |m| &m.id),
        index(&after.media, |m| &m.id),
        &mut out,
    );
    let truncated = out.len() > DIFF_LIMIT;
    out.truncate(DIFF_LIMIT);
    (out, truncated)
}

/// What `remove_silence` found and did.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SilenceRemoval {
    /// The spans cut, latest first, in the timeline's times before any cut.
    pub cuts: Vec<analysis::AudioInterval>,
    /// Total seconds those spans cover.
    pub removed_seconds: f64,
    /// Caveats from the analysis, e.g. clips whose filters it ignored.
    pub warnings: Vec<String>,
    /// The edit plan's report; absent when there was nothing to cut.
    pub plan: Option<EditPlanResult>,
}

/// What `detect_scenes` found.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneDetection {
    /// What was analysed: `media:<id>` or `clip:<id>`.
    pub target: String,
    /// The cuts, earliest first.
    pub cuts: Vec<analysis::SceneCut>,
    /// Markers dropped on the timeline, when asked for.
    pub markers_added: usize,
    /// Caveats, e.g. a speed curve the mapping ignores.
    pub warnings: Vec<String>,
}

/// What `detect_beats` found.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeatDetection {
    /// What was analysed.
    pub target: String,
    /// The tempo, when the beats are regular enough to have one.
    pub bpm: Option<f64>,
    /// The beats, earliest first.
    pub beats: Vec<f64>,
    /// Markers dropped on the timeline, when asked for.
    pub markers_added: usize,
    /// Caveats from the analysis.
    pub warnings: Vec<String>,
}

/// What `cut_to_beats` planned and changed.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeatCutResult {
    /// Beat markers which crossed at least one target clip.
    pub beats_used: usize,
    /// Total clip pieces created.
    pub splits: usize,
    /// The transactional edit report; absent when no marker crossed a clip.
    pub plan: Option<EditPlanResult>,
}

/// Commands as the JSON operations an edit plan takes.
fn commands_as_operations(commands: &[Command]) -> Vec<serde_json::Value> {
    commands
        .iter()
        .map(|command| serde_json::to_value(command).expect("commands serialise"))
        .collect()
}

/// Replaces every string equal to `$name` with the id that reference
/// resolved to. An unknown name is an error rather than a literal, so a typo
/// cannot silently address the wrong object.
fn substitute_refs(
    value: &mut serde_json::Value,
    refs: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    match value {
        serde_json::Value::String(text) => {
            if let Some(name) = text.strip_prefix('$') {
                *text = refs
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unknown reference ${name}; refs must be defined by an earlier operation that mints an id"))?;
            }
            Ok(())
        }
        serde_json::Value::Array(items) => items
            .iter_mut()
            .try_for_each(|item| substitute_refs(item, refs)),
        serde_json::Value::Object(map) => map
            .values_mut()
            .try_for_each(|item| substitute_refs(item, refs)),
        _ => Ok(()),
    }
}

/// One diagnostic from [`AgentEngine::health_check`]. `code` is stable and
/// machine-readable; `remediation` says what to do when `ok` is false.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheck {
    /// What was checked.
    pub name: &'static str,
    /// Stable identifier of the outcome, e.g. `config_dir_unwritable`.
    pub code: &'static str,
    /// Whether the check passed.
    pub ok: bool,
    /// Human-readable detail.
    pub message: String,
    /// What to do about a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<&'static str>,
}

/// The result of [`AgentEngine::health_check`].
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthReport {
    /// True when every check passed.
    pub healthy: bool,
    /// Per-check results.
    pub checks: Vec<HealthCheck>,
}

fn writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let probe = dir.join(format!(".puppetcat-health-{}", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|error| error.to_string())?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn shape(project: &puppetcat_project::Project) -> (usize, usize, usize, f64) {
    let timeline = project.active();
    (
        timeline.clips.len(),
        timeline.markers.len(),
        project.media.len(),
        timeline.duration(),
    )
}

/// A session plus the cross-process claim that makes it safe to edit: for as
/// long as this exists, no `puppetcat` window will accept input on the same
/// project (see `puppetcat_host::lock`). Bundled with the session, not held
/// separately, so replacing or clearing one always releases the other in the
/// same step - an agent never holds the lock for a project it has stopped
/// editing.
struct OpenProject {
    session: puppetcat_host::Session,
    /// The agent's claim on the project. `None` for a session the window has
    /// lent for one call: the window already holds the project, and the lent
    /// session goes back to it when the call ends.
    _lock: Option<SlotLock>,
}

impl std::ops::Deref for OpenProject {
    type Target = puppetcat_host::Session;
    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl std::ops::DerefMut for OpenProject {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session
    }
}

/// One open project's session, plus what an agent needs around it that a
/// human gets from the window: a place to render a still, and the one
/// export slot.
pub struct AgentEngine {
    dirs: puppetcat_host::AppDirs,
    pool: ReaderPool,
    titles: puppetcat_host::Titles,
    open: Mutex<Option<OpenProject>>,
    export: ExportJob,
    transcriber: std::sync::Arc<puppetcat_speech::Transcriber>,
    speech: std::sync::Arc<puppetcat_speech::Speech>,
}

impl AgentEngine {
    /// Locates this machine's app directories and starts with no project
    /// open.
    pub fn new() -> Result<Self, String> {
        Self::with_dirs(puppetcat_host::AppDirs::locate()?)
    }

    /// Starts with no project open, against `dirs` rather than this
    /// machine's real ones - the seam tests use so they never touch the
    /// real recents list (`puppetcat_host::AppDirs::under` builds a scratch
    /// one).
    fn with_dirs(dirs: puppetcat_host::AppDirs) -> Result<Self, String> {
        let titles = puppetcat_host::Titles::new(&dirs);
        Ok(Self {
            dirs,
            pool: ReaderPool::with_defaults(),
            titles,
            open: Mutex::new(None),
            export: ExportJob::new(),
            transcriber: std::sync::Arc::new(puppetcat_speech::Transcriber::new()),
            speech: std::sync::Arc::new(puppetcat_speech::Speech::new()),
        })
    }

    /// An engine for the window to host: it shares the window's export slot,
    /// so an export started here and one started in the window can never run
    /// together, and it works on whatever session the window lends it (see
    /// [`AgentEngine::lend_in`]).
    pub fn for_window(
        dirs: puppetcat_host::AppDirs,
        exporter: puppetcat_host::export::Exporter,
    ) -> Result<Self, String> {
        let mut engine = Self::with_dirs(dirs)?;
        engine.export = ExportJob::with_exporter(exporter);
        Ok(engine)
    }

    /// The app directories this engine works against.
    pub fn dirs(&self) -> puppetcat_host::AppDirs {
        self.dirs.clone()
    }

    /// Whether a project is open in this engine right now.
    pub fn has_project(&self) -> bool {
        self.session_lock().is_some()
    }

    /// Takes a session on loan - the window's, for one tool call - in place of
    /// opening one. `None` leaves the engine with no project, as when the
    /// window has nothing open.
    pub fn lend_in(&self, session: Option<puppetcat_host::Session>) {
        *self.session_lock() = session.map(|session| OpenProject {
            session,
            _lock: None,
        });
    }

    /// Gives back whatever session the engine holds: the one lent in, or the
    /// one a tool opened or created meanwhile. Releases any claim the engine
    /// took on it, so the window can open it. `None` if the call closed it.
    pub fn lend_out(&self) -> Option<puppetcat_host::Session> {
        self.session_lock().take().map(|open| open.session)
    }

    fn session_lock(&self) -> std::sync::MutexGuard<'_, Option<OpenProject>> {
        self.open.lock().expect("session mutex")
    }

    /// Creates a new project folder and opens it as the active session.
    pub fn create_project(
        &self,
        location: &str,
        name: &str,
        width: u32,
        height: u32,
        rate_num: i64,
        rate_den: i64,
    ) -> Result<puppetcat_host::ProjectInfo, String> {
        let info =
            puppetcat_host::projects::create(location, name, width, height, rate_num, rate_den)?;
        self.open_session(&info)?;
        Ok(info)
    }

    /// Opens an existing project folder as the active session, replacing
    /// whatever was open (unsaved edits are lost - call `save_project`
    /// first if they matter).
    pub fn open_project(&self, path: &str) -> Result<puppetcat_host::ProjectInfo, String> {
        let info = puppetcat_host::projects::open(path)?;
        self.open_session(&info)?;
        Ok(info)
    }

    fn open_session(&self, info: &puppetcat_host::ProjectInfo) -> Result<(), String> {
        let mut guard = self.session_lock();
        // Release this project's own lock first when it is the very path
        // being reopened, so reopening it never reads as some other agent
        // already holding it. A *different* open project is left alone
        // until the new one has actually opened, so a failed switch does
        // not lose it.
        if guard.as_ref().is_some_and(|open| {
            puppetcat_host::projects::same_path(open.session.path(), &info.path)
        }) {
            *guard = None;
        }
        // A session the window lent for this call is the window's work: save
        // it before it is replaced, so switching projects through the window
        // does not cost the edits that were never saved.
        if let Some(open) = guard.as_mut()
            && open._lock.is_none()
        {
            open.session.save(None, None, None)?;
        }
        let lock = SlotLock::try_acquire(Path::new(&info.path), Slot::Agent)
            .ok_or_else(|| "another agent session already has this project open".to_owned())?;
        let session = puppetcat_host::Session::open_info(info)?;
        let _ = puppetcat_host::projects::remember(&self.dirs.config, info);
        *guard = Some(OpenProject {
            session,
            _lock: Some(lock),
        });
        Ok(())
    }

    /// Saves the active session, then closes it. A no-op if nothing is open.
    pub fn close_project(&self) -> Result<(), String> {
        let mut guard = self.session_lock();
        if let Some(session) = guard.as_mut() {
            session.save(None, None, None)?;
        }
        *guard = None;
        Ok(())
    }

    /// Saves the active session in place.
    pub fn save_project(&self) -> Result<(), String> {
        let mut guard = self.session_lock();
        let session = guard.as_mut().ok_or_else(no_project)?;
        session.save(None, None, None)
    }

    /// Every project this machine has opened before, most recent first.
    pub fn list_recent_projects(&self) -> Vec<puppetcat_host::ProjectInfo> {
        puppetcat_host::projects::list(&self.dirs.config)
    }

    /// The active session's current state - the project, undo/redo flags,
    /// settings - without applying anything.
    pub fn get_state(&self) -> Result<puppetcat_host::EditorView, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        Ok(session.view())
    }

    /// The one place every edit - curated tool or raw escape hatch alike -
    /// funnels through, same as `Session::apply` already is for the window.
    pub fn apply(&self, command: Command) -> Result<puppetcat_host::EditorView, String> {
        let mut guard = self.session_lock();
        let session = guard.as_mut().ok_or_else(no_project)?;
        session.apply(command)
    }

    /// Runs a list of commands as one transaction against an expected
    /// revision. The plan is staged on a copy, validated, and only then
    /// committed as a single undo step; any failure - stale revision, a bad
    /// command, a newly introduced validation error - commits nothing.
    /// `dry_run` stages and reports without committing.
    pub fn apply_edit_plan(
        &self,
        expected_revision: u64,
        operations: Vec<serde_json::Value>,
        dry_run: bool,
        validate: bool,
    ) -> Result<EditPlanResult, String> {
        let mut guard = self.session_lock();
        let session = guard.as_mut().ok_or_else(no_project)?;
        let old_revision = session.revision();
        if expected_revision != old_revision {
            return Err(format!(
                "stale revision: expected {expected_revision}, project is at {old_revision}; \
                 re-read state and rebuild the plan"
            ));
        }
        let mut refs: std::collections::BTreeMap<String, String> = Default::default();
        let mut names: Vec<Option<String>> = Vec::with_capacity(operations.len());
        let count = operations.len();
        let mut pending = operations.into_iter();
        let staged = session.stage_with(count, |index, created| {
            // Record what the previous operation minted under its ref name.
            if let (Some(Some(name)), Some(Some(id))) = (names.last(), created.last()) {
                refs.insert(name.clone(), id.clone());
            }
            let mut value = pending.next().expect("counted");
            let name = match value
                .as_object_mut()
                .and_then(|object| object.remove("ref"))
            {
                Some(serde_json::Value::String(name)) if !name.is_empty() => Some(name),
                Some(_) => {
                    return Err(format!("operation {index}: ref must be a non-empty string"));
                }
                None => None,
            };
            substitute_refs(&mut value, &refs)
                .map_err(|error| format!("operation {index}: {error}"))?;
            names.push(name);
            crate::dto::parse_raw_command(value)
                .map_err(|error| format!("operation {index}: {error}"))
        })?;
        let ref_ids: std::collections::BTreeMap<String, String> = names
            .iter()
            .zip(&staged.created_ids)
            .filter_map(|(name, id)| Some((name.clone()?, id.clone()?)))
            .collect();
        let before = session.project();
        let (clips_before, markers_before, media_before, duration_before) = shape(before);
        let (clips_after, markers_after, media_after, duration_after) = shape(&staged.project);
        let validation = if validate {
            let report = query::validate(&staged.project, None)?;
            let baseline = query::validate(before, None)?;
            if report.errors > baseline.errors {
                return Err(format!(
                    "plan rejected: it introduces {} validation error(s); first: {}",
                    report.errors - baseline.errors,
                    report
                        .issues
                        .iter()
                        .find(|issue| issue.severity == "error")
                        .map(|issue| issue.message.as_str())
                        .unwrap_or("unknown")
                ));
            }
            Some(report)
        } else {
            None
        };
        let (diff, diff_truncated) = diff_projects(before, &staged.project);
        let created_ids = staged.created_ids.clone();
        let changed = staged.applied;
        if !dry_run {
            session.commit(staged);
        }
        Ok(EditPlanResult {
            committed: !dry_run && changed,
            dry_run,
            old_revision,
            new_revision: if dry_run || !changed {
                old_revision
            } else {
                session.revision()
            },
            created_ids,
            refs: ref_ids,
            clips_delta: clips_after as i64 - clips_before as i64,
            markers_delta: markers_after as i64 - markers_before as i64,
            media_delta: media_after as i64 - media_before as i64,
            duration_before,
            duration_after,
            validation,
            diff,
            diff_truncated,
        })
    }

    /// Checks what an edit session depends on - writable app and scratch
    /// directories, the active project and its lock - and reports each as a
    /// coded result. There are no external encoders or probes to find: media
    /// is decoded and encoded in-process.
    pub fn health_check(&self) -> HealthReport {
        let mut checks = Vec::new();
        let mut dir_check = |name, ok_code, bad_code, dir: &Path, fix| {
            let result = writable(dir);
            let ok = result.is_ok();
            checks.push(HealthCheck {
                name,
                code: if ok { ok_code } else { bad_code },
                ok,
                message: match result {
                    Ok(()) => format!("{} is writable", dir.display()),
                    Err(error) => format!("{}: {error}", dir.display()),
                },
                remediation: Some(fix).filter(|_| !ok),
            });
        };
        dir_check(
            "config directory",
            "config_dir_ok",
            "config_dir_unwritable",
            &self.dirs.config,
            "Fix permissions on the config directory so recents can be saved.",
        );
        dir_check(
            "scratch directory",
            "scratch_dir_ok",
            "scratch_dir_unwritable",
            &std::env::temp_dir(),
            "Free space or fix permissions on the system temp directory.",
        );
        let renderer = puppetcat_export::renderer();
        checks.push(HealthCheck {
            name: "renderer",
            code: if renderer == "gpu" {
                "renderer_gpu"
            } else {
                "renderer_cpu"
            },
            ok: true,
            message: if renderer == "gpu" {
                "exports and snapshots are drawn on the GPU, like the window".to_owned()
            } else {
                "no graphics adapter was found: exports and snapshots are drawn on the CPU, \
                 and effects that only have a shader are not applied"
                    .to_owned()
            },
            remediation: None,
        });
        let guard = self.session_lock();
        checks.push(match guard.as_ref() {
            Some(open) => HealthCheck {
                name: "active project",
                code: "project_open",
                ok: true,
                message: format!("{} is open and locked by this agent", open.session.path()),
                remediation: None,
            },
            None => HealthCheck {
                name: "active project",
                code: "no_project",
                ok: true,
                message: "no project is open".to_owned(),
                remediation: None,
            },
        });
        HealthReport {
            healthy: checks.iter().all(|check| check.ok),
            checks,
        }
    }

    /// Undoes the last applied edit.
    pub fn undo(&self) -> Result<puppetcat_host::EditorView, String> {
        let mut guard = self.session_lock();
        let session = guard.as_mut().ok_or_else(no_project)?;
        Ok(session.undo())
    }

    /// Redoes the last undone edit.
    pub fn redo(&self) -> Result<puppetcat_host::EditorView, String> {
        let mut guard = self.session_lock();
        let session = guard.as_mut().ok_or_else(no_project)?;
        Ok(session.redo())
    }

    /// Probes a file and applies it into the bin as one step - the agent's
    /// two-step import (probe, then `AddMedia`) collapsed into one call.
    pub fn import_media(&self, path: &str) -> Result<puppetcat_host::EditorView, String> {
        let summary = puppetcat_host::media::probe(path)?;
        self.apply(Command::AddMedia {
            item: summary.to_new_media(),
        })
    }

    /// Adds standard black bookends without asking the caller to manufacture
    /// media or coordinate clips and markers. The generated one-pixel PNG is
    /// project-owned and reused on subsequent calls; the timeline mutation
    /// itself is one command and therefore one undo step.
    pub fn add_fade_to_black(
        &self,
        track_id: Option<String>,
        duration: f64,
        transition_duration: f64,
        shift_all_tracks: bool,
        shift_free_markers: bool,
    ) -> Result<puppetcat_host::EditorView, String> {
        let mut guard = self.session_lock();
        let session = guard.as_mut().ok_or_else(no_project)?;
        puppetcat_host::bookends::add_fade_to_black(
            session,
            track_id,
            duration,
            transition_duration,
            shift_all_tracks,
            shift_free_markers,
        )
    }

    /// A copy of the open project, so analysis can decode media without
    /// holding the session lock.
    fn project_snapshot(&self) -> Result<puppetcat_project::Project, String> {
        let guard = self.session_lock();
        Ok(guard.as_ref().ok_or_else(no_project)?.project().clone())
    }

    /// The audio tracks a bin item's file carries, in file order. A clip's
    /// `audioTrack` is an index into this list.
    pub fn audio_tracks(
        &self,
        media_id: &str,
    ) -> Result<Vec<puppetcat_host::media::AudioStreamInfo>, String> {
        let project = self.project_snapshot()?;
        let media = project
            .media
            .iter()
            .find(|item| item.id == media_id)
            .ok_or_else(|| format!("no media item {media_id:?}"))?;
        puppetcat_host::media::probe(&media.path).map(|summary| summary.audio_tracks)
    }

    /// Analyses one bin item, one timeline clip, or the active timeline's
    /// audible mix. Times are source-local for a media item and timeline
    /// times for clip/timeline targets.
    #[allow(clippy::too_many_arguments)]
    pub fn analyze_audio(
        &self,
        media_id: Option<String>,
        clip_id: Option<String>,
        start: Option<f64>,
        end: Option<f64>,
        bucket_seconds: f64,
        silence_threshold_db: f64,
        min_silence: f64,
        include_buckets: bool,
    ) -> Result<AudioAnalysis, String> {
        analysis::analyze_audio(
            &self.project_snapshot()?,
            media_id,
            clip_id,
            start,
            end,
            bucket_seconds,
            silence_threshold_db,
            min_silence,
            include_buckets,
        )
    }

    /// Finds the cuts in a bin item's video, or in the stretch of it one
    /// timeline clip shows, by comparing consecutive frames. Times are
    /// source seconds for a media item and timeline seconds for a clip.
    /// With `add_markers`, a clip's cuts are dropped on the timeline as
    /// markers in one undoable edit.
    #[allow(clippy::too_many_arguments)]
    pub fn detect_scenes(
        &self,
        media_id: Option<String>,
        clip_id: Option<String>,
        start: Option<f64>,
        end: Option<f64>,
        threshold: f64,
        min_scene: f64,
        add_markers: bool,
    ) -> Result<SceneDetection, String> {
        if add_markers && clip_id.is_none() {
            return Err("addMarkers needs a clipId: markers live on the timeline".to_owned());
        }
        let revision = self.get_state()?.revision;
        let scan = analysis::scan_scenes(
            &self.project_snapshot()?,
            media_id,
            clip_id,
            start,
            end,
            threshold,
            min_scene,
        )?;
        let mut markers_added = 0;
        if add_markers && !scan.cuts.is_empty() {
            self.apply_edit_plan(
                revision,
                commands_as_operations(&analysis::marker_commands(&scan.cuts)),
                false,
                true,
            )?;
            markers_added = scan.cuts.len();
        }
        Ok(SceneDetection {
            target: scan.target,
            cuts: scan.cuts,
            markers_added,
            warnings: scan.warnings,
        })
    }

    /// Finds the beats in a bin item, one clip, or the timeline's audible mix.
    /// With `add_markers`, a clip's or the timeline's beats are dropped on the
    /// timeline as markers in one undoable edit.
    #[allow(clippy::too_many_arguments)]
    pub fn detect_beats(
        &self,
        media_id: Option<String>,
        clip_id: Option<String>,
        start: Option<f64>,
        end: Option<f64>,
        sensitivity: f64,
        add_markers: bool,
    ) -> Result<BeatDetection, String> {
        if add_markers && media_id.is_some() {
            return Err(
                "addMarkers needs a clipId or the whole timeline: markers live on the timeline"
                    .to_owned(),
            );
        }
        let revision = self.get_state()?.revision;
        let scan = analysis::scan_beats(
            &self.project_snapshot()?,
            media_id,
            clip_id,
            start,
            end,
            sensitivity,
        )?;
        let mut markers_added = 0;
        if add_markers && !scan.beats.is_empty() {
            self.apply_edit_plan(
                revision,
                commands_as_operations(&analysis::beat_marker_commands(&scan.beats)),
                false,
                true,
            )?;
            markers_added = scan.beats.len();
        }
        Ok(BeatDetection {
            target: scan.target,
            bpm: scan.bpm,
            beats: scan.beats,
            markers_added,
            warnings: scan.warnings,
        })
    }

    /// Splits visual clips at existing `Beat …` timeline markers. With no
    /// clip ids, every visual clip is eligible. The cuts are one undo step.
    pub fn cut_to_beats(
        &self,
        clip_ids: Vec<String>,
        start: Option<f64>,
        end: Option<f64>,
        dry_run: bool,
    ) -> Result<BeatCutResult, String> {
        let revision = self.get_state()?.revision;
        let cuts = analysis::cut_to_beats(&self.project_snapshot()?, &clip_ids, start, end)?;
        let plan = if cuts.commands.is_empty() {
            None
        } else {
            Some(self.apply_edit_plan(
                revision,
                commands_as_operations(&cuts.commands),
                dry_run,
                true,
            )?)
        };
        Ok(BeatCutResult {
            beats_used: cuts.beats_used,
            splits: cuts.splits,
            plan,
        })
    }

    /// Cuts the silence out of the active timeline, or out of one clip's
    /// stretch of it: analyses the audio, shrinks every silent run by
    /// `padding`, and ripple-deletes what is left as one undoable edit.
    /// Every lane is cut together so picture and sound stay in step - unless
    /// `track_ids` says otherwise. `dry_run` reports the plan and commits
    /// nothing. Whatever has no sound under it counts as silent, so a
    /// picture-only stretch is cut too: scope it with `clip_id`, a time
    /// range or `track_ids`.
    #[allow(clippy::too_many_arguments)]
    pub fn remove_silence(
        &self,
        clip_id: Option<String>,
        start: Option<f64>,
        end: Option<f64>,
        silence_threshold_db: f64,
        min_silence: f64,
        padding: f64,
        track_ids: Vec<String>,
        dry_run: bool,
    ) -> Result<SilenceRemoval, String> {
        let revision = self.get_state()?.revision;
        let scan = analysis::scan_silence(
            &self.project_snapshot()?,
            clip_id,
            start,
            end,
            silence_threshold_db,
            min_silence,
            padding,
        )?;
        let plan = if scan.cuts.is_empty() {
            None
        } else {
            let commands = analysis::silence_commands(&scan.cuts, &track_ids);
            Some(self.apply_edit_plan(
                revision,
                commands_as_operations(&commands),
                dry_run,
                true,
            )?)
        };
        Ok(SilenceRemoval {
            cuts: scan.cuts,
            removed_seconds: scan.removed_seconds,
            warnings: scan.warnings,
            plan,
        })
    }

    /// Returns a compact, optionally filtered summary of one timeline.
    #[allow(clippy::too_many_arguments)]
    pub fn timeline_summary(
        &self,
        timeline_id: Option<&str>,
        include_clips: bool,
        include_markers: bool,
        track_id: Option<&str>,
        start: Option<f64>,
        end: Option<f64>,
        limit: usize,
    ) -> Result<TimelineSummary, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        query::timeline_summary(
            session.project(),
            timeline_id,
            include_clips,
            include_markers,
            track_id,
            start,
            end,
            limit,
        )
    }

    /// Looks up one clip without serializing the whole project.
    pub fn get_clip(
        &self,
        clip_id: &str,
        timeline_id: Option<&str>,
    ) -> Result<puppetcat_project::model::Clip, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        query::clip(session.project(), clip_id, timeline_id)
    }

    /// Looks up one media-bin item without serializing the whole project.
    pub fn get_media(&self, media_id: &str) -> Result<puppetcat_project::model::MediaItem, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        query::media(session.project(), media_id)
    }

    /// Checks project references, times, files, transitions, and markers.
    pub fn validate_timeline(&self, timeline_id: Option<&str>) -> Result<ValidationReport, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        query::validate(session.project(), timeline_id)
    }

    /// Renders the active session at `time` to PNG bytes - the "see the
    /// timeline" capability the window has and an agent otherwise wouldn't.
    pub fn render_snapshot(
        &self,
        time: f64,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<Vec<u8>, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        crate::snapshot::render_still(session, &self.titles, &self.pool, time, width, height)
    }

    /// Renders several instants with the same preview path as exports and
    /// combines them into one image. Optional paths let callers persist the
    /// contact sheet and each full-resolution source frame without shelling
    /// out to image utilities.
    #[allow(clippy::too_many_arguments)]
    pub fn render_contact_sheet(
        &self,
        times: Vec<f64>,
        width: Option<u32>,
        height: Option<u32>,
        columns: Option<u32>,
        output: Option<String>,
        frames_output_dir: Option<String>,
    ) -> Result<crate::snapshot::ContactSheet, String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        crate::snapshot::render_contact_sheet(
            session,
            &self.titles,
            &self.pool,
            &times,
            width,
            height,
            columns,
            output.as_deref().map(Path::new),
            frames_output_dir.as_deref().map(Path::new),
        )
    }

    /// Starts exporting the active session. Errs immediately if one is
    /// already running; use `export_status` to poll the render itself.
    ///
    /// `range` limits the export to part of the timeline; see
    /// [`ExportRangeArgs`].
    pub fn start_export(
        &self,
        output: &str,
        crf: u8,
        preset: &str,
        range: &ExportRangeArgs,
    ) -> Result<(), String> {
        let guard = self.session_lock();
        let session = guard.as_ref().ok_or_else(no_project)?;
        let range = range.resolve(session.project().active())?;
        let titles = self
            .titles
            .clips(
                session.project(),
                session.settings().width,
                session.settings().height,
            )
            .into_iter()
            .map(|title| title.clip)
            .collect();
        let spec = puppetcat_host::export::ExportSpec {
            output: output.to_owned(),
            scratch_dir: puppetcat_host::export::temp_folder_preference(&self.dirs),
            crf,
            preset: preset.to_owned(),
            range,
        };
        self.export.start(session, spec, titles)
    }

    /// The running (or most recently finished) export's last known progress.
    pub fn export_status(&self) -> ExportStatus {
        self.export.status()
    }
}

fn no_project() -> String {
    "no project is open - call create_project or open_project first".to_owned()
}

/// Which part of the timeline an export covers, as an agent states it: by
/// seconds, by marker, or a mix (a marker for one end, seconds for the
/// other). Nothing at all is the whole timeline.
#[derive(Clone, Debug, Default)]
pub struct ExportRangeArgs {
    /// Seconds where the extract begins.
    pub start: Option<f64>,
    /// Seconds where the extract ends.
    pub end: Option<f64>,
    /// A marker (id or name) on the active timeline to begin at.
    pub from_marker: Option<String>,
    /// A marker (id or name) on the active timeline to end at.
    pub to_marker: Option<String>,
}

impl ExportRangeArgs {
    /// The `(start, end)` seconds this names on `timeline`, or `None` for
    /// the whole thing. An end left open runs to the end of the edit, a
    /// start left open begins at zero - but naming a marker or a time for
    /// either end makes it a range.
    fn resolve(
        &self,
        timeline: &puppetcat_project::model::Timeline,
    ) -> Result<Option<(f64, f64)>, String> {
        let marker_time = |key: &str| -> Result<f64, String> {
            let matches =
                |marker: &&puppetcat_project::model::Marker| marker.id == key || marker.name == key;
            timeline
                .markers
                .iter()
                .find(matches)
                .map(|marker| marker.time)
                .ok_or_else(|| format!("no marker \"{key}\" on the active timeline"))
        };
        if self.start.is_some() && self.from_marker.is_some() {
            return Err("give either start or fromMarker, not both".to_owned());
        }
        if self.end.is_some() && self.to_marker.is_some() {
            return Err("give either end or toMarker, not both".to_owned());
        }
        let start = match (&self.from_marker, self.start) {
            (Some(key), _) => Some(marker_time(key)?),
            (None, start) => start,
        };
        let end = match (&self.to_marker, self.end) {
            (Some(key), _) => Some(marker_time(key)?),
            (None, end) => end,
        };
        if start.is_none() && end.is_none() {
            return Ok(None);
        }
        let start = start.unwrap_or(0.0);
        let end = end.unwrap_or(f64::MAX);
        if end <= start {
            return Err(format!(
                "the export range is empty: it ends at {end:.2}s, before it starts at {start:.2}s"
            ));
        }
        Ok(Some((start, end)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_range_resolves_markers_and_seconds() {
        use puppetcat_project::model::{Marker, Project};
        let mut project = Project::new();
        for (id, name, time) in [("mk1", "intro", 2.0), ("mk2", "outro", 8.0)] {
            project.active_mut().markers.push(Marker {
                id: id.to_owned(),
                name: name.to_owned(),
                time,
                clip_id: None,
                offset: 0.0,
            });
        }
        let timeline = project.active();
        let args = |start, end, from: Option<&str>, to: Option<&str>| ExportRangeArgs {
            start,
            end,
            from_marker: from.map(str::to_owned),
            to_marker: to.map(str::to_owned),
        };
        assert_eq!(args(None, None, None, None).resolve(timeline), Ok(None));
        assert_eq!(
            args(None, None, Some("mk1"), Some("outro")).resolve(timeline),
            Ok(Some((2.0, 8.0)))
        );
        assert_eq!(
            args(Some(1.0), None, None, Some("mk2")).resolve(timeline),
            Ok(Some((1.0, 8.0)))
        );
        assert!(
            args(None, None, Some("nope"), None)
                .resolve(timeline)
                .is_err()
        );
        assert!(
            args(Some(1.0), None, Some("mk1"), None)
                .resolve(timeline)
                .is_err()
        );
        assert!(
            args(Some(5.0), Some(5.0), None, None)
                .resolve(timeline)
                .is_err()
        );
    }

    /// A scratch root for one test: a project location and, critically, its
    /// own `AppDirs` (see `engine` below) - the tests here must never touch
    /// this machine's real recents list.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "puppetcat-agent-engine-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// An `AgentEngine` rooted entirely under `root`, so `create_project`'s
    /// call to `projects::remember` writes a scratch recents list instead of
    /// this machine's real one.
    fn engine(root: &std::path::Path) -> AgentEngine {
        AgentEngine::with_dirs(puppetcat_host::AppDirs::under(&root.join("dirs")))
            .expect("builds against a scratch AppDirs")
    }

    /// Two `AgentEngine`s stand in for two separate `puppetcat-agent-mcp`
    /// processes: each opens its own file handle on the same lock file, so
    /// this exercises the same OS-level exclusion two real processes would
    /// hit, without actually spawning any.
    #[test]
    fn a_second_agent_cannot_open_a_project_the_first_already_has() {
        let root = scratch("two-agents");
        let first = engine(&root);
        let info = first
            .create_project(
                &root.join("projects").to_string_lossy(),
                "Shared",
                1920,
                1080,
                30,
                1,
            )
            .expect("creates and opens");

        let second = engine(&root);
        let error = second
            .open_project(&info.path)
            .expect_err("the first agent still has it open");
        assert!(error.contains("already"), "got: {error}");

        first.close_project().expect("releases the lock");
        second
            .open_project(&info.path)
            .expect("free once the first agent closes it");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The window's slot is independent of the agent's: a window watching
    /// this project must be able to see the agent's slot as held without
    /// that check ever depending on, or contending with, the window's own.
    #[test]
    fn the_agent_slot_never_blocks_the_window_slot() {
        let root = scratch("agent-vs-window");
        let agent = engine(&root);
        let info = agent
            .create_project(
                &root.join("projects").to_string_lossy(),
                "Shared",
                1920,
                1080,
                30,
                1,
            )
            .expect("creates and opens");

        assert!(puppetcat_host::SlotLock::is_held(
            Path::new(&info.path),
            Slot::Agent
        ));
        let window = puppetcat_host::SlotLock::try_acquire(Path::new(&info.path), Slot::Window);
        assert!(window.is_some(), "the window slot must still be free");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reopening the very project already open here must not read as some
    /// other agent holding it - a client re-issuing `open_project` on its
    /// own project should just get a fresh session, not an error.
    #[test]
    fn reopening_the_same_project_here_succeeds() {
        let root = scratch("reopen-self");
        let agent = engine(&root);
        let info = agent
            .create_project(
                &root.join("projects").to_string_lossy(),
                "Shared",
                1920,
                1080,
                30,
                1,
            )
            .expect("creates and opens");
        agent
            .open_project(&info.path)
            .expect("reopening its own project is not a conflict");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_edit_plan_is_atomic_resolves_refs_and_checks_the_revision() {
        use serde_json::json;
        let root = scratch("edit-plan");
        let agent = engine(&root);
        agent
            .create_project(
                &root.join("projects").to_string_lossy(),
                "Plan",
                1920,
                1080,
                30,
                1,
            )
            .expect("creates and opens");
        let revision = agent.get_state().expect("state").revision;
        let tracks = agent
            .get_state()
            .expect("state")
            .project
            .active()
            .tracks
            .len();
        let plan = || {
            vec![
                json!({"op": "addTrack", "ref": "lane"}),
                json!({"op": "renameTrack", "trackId": "$lane", "name": "Overlay"}),
            ]
        };

        // A dry run reports but changes nothing.
        let dry = agent
            .apply_edit_plan(revision, plan(), true, true)
            .expect("dry run");
        assert!(!dry.committed);
        assert_eq!(dry.new_revision, revision);
        assert_eq!(agent.get_state().unwrap().revision, revision);

        // A bad operation commits nothing, even after a good one.
        let bad = vec![
            json!({"op": "addTrack"}),
            json!({"op": "renameTrack", "trackId": "$nope", "name": "x"}),
        ];
        assert!(agent.apply_edit_plan(revision, bad, false, true).is_err());
        assert_eq!(
            agent.get_state().unwrap().project.active().tracks.len(),
            tracks
        );

        // The real run resolves the ref and is one undo step.
        let done = agent
            .apply_edit_plan(revision, plan(), false, true)
            .expect("commits");
        assert!(done.committed);
        assert_ne!(done.new_revision, revision);
        let lane = done.refs.get("lane").expect("ref resolved").clone();
        let state = agent.get_state().unwrap();
        let track = state.project.active().track(&lane).expect("track exists");
        assert_eq!(track.name, "Overlay");

        // The old revision is now stale.
        let stale = agent
            .apply_edit_plan(revision, plan(), false, true)
            .expect_err("stale");
        assert!(stale.contains("stale"), "got: {stale}");

        agent.undo().expect("undo");
        assert_eq!(
            agent.get_state().unwrap().project.active().tracks.len(),
            tracks
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn health_check_reports_coded_results() {
        let root = scratch("health");
        let agent = engine(&root);
        let report = agent.health_check();
        assert!(report.healthy);
        assert!(report.checks.iter().any(|check| check.code == "no_project"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lifecycle_moves_and_renames_without_overwriting() {
        let root = scratch("lifecycle");
        let agent = engine(&root);
        let info = agent
            .create_project(
                &root.join("projects").to_string_lossy(),
                "Life",
                1920,
                1080,
                30,
                1,
            )
            .expect("creates");

        let exports = root.join("exports");
        assert!(
            agent
                .set_export_directory(&exports.to_string_lossy(), false)
                .is_err()
        );
        agent
            .set_export_directory(&exports.to_string_lossy(), true)
            .expect("creates");
        assert_eq!(agent.rename_project("Renamed").unwrap(), "Renamed");
        assert!(agent.rename_project("  ").is_err());

        let target = root.join("projects").join("Moved");
        std::fs::create_dir_all(&target).unwrap();
        assert!(
            agent.move_project(&target.to_string_lossy()).is_err(),
            "existing destination"
        );
        std::fs::remove_dir(&target).unwrap();
        let moved = agent
            .move_project(&target.to_string_lossy())
            .expect("moves");
        assert!(moved.path.ends_with("Moved"));
        assert!(!Path::new(&info.path).exists());
        assert!(agent.get_state().is_ok());

        let (from, to) = (root.join("a.mp4"), root.join("out").join("b.mp4"));
        std::fs::write(&from, b"video").unwrap();
        let report = agent
            .move_output(&from.to_string_lossy(), &to.to_string_lossy(), false, true)
            .expect("moves");
        assert_eq!(report.bytes, 5);
        assert!(!from.exists() && to.exists());
        std::fs::write(&from, b"other").unwrap();
        assert!(
            agent
                .move_output(&from.to_string_lossy(), &to.to_string_lossy(), false, true)
                .is_err()
        );
        assert!(from.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn relink_reports_missing_files_and_changes_nothing() {
        let root = scratch("relink");
        let agent = engine(&root);
        agent
            .create_project(
                &root.join("projects").to_string_lossy(),
                "Relink",
                1920,
                1080,
                30,
                1,
            )
            .expect("creates");
        agent
            .apply(Command::AddMedia {
                item: puppetcat_project::commands::NewMedia {
                    path: "/old/clip.mp4".to_owned(),
                    name: "clip.mp4".to_owned(),
                    duration: Some(2.0),
                    kind: puppetcat_project::model::MediaKind::Video,
                    width: None,
                    height: None,
                    frame_rate: None,
                    frame_rate_fraction: None,
                    video_codec: None,
                    audio_codec: None,
                    has_audio: false,
                },
            })
            .expect("adds");
        let revision = agent.get_state().unwrap().revision;
        let report = agent
            .relink_media(
                vec![],
                Some(("/old".to_owned(), "/nowhere".to_owned())),
                false,
            )
            .expect("reports");
        assert!(!report.committed);
        assert_eq!(report.items[0].status, "missing");
        assert_eq!(agent.get_state().unwrap().revision, revision);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A scratch project holding one 10s video clip on track T1.
    fn project_with_clip(name: &str) -> (std::path::PathBuf, AgentEngine, String) {
        let root = scratch(name);
        let agent = engine(&root);
        agent
            .create_project(
                &root.join("projects").to_string_lossy(),
                name,
                1920,
                1080,
                30,
                1,
            )
            .expect("creates");
        let view = agent
            .apply(Command::AddMedia {
                item: puppetcat_project::commands::NewMedia {
                    path: "/nowhere/clip.mp4".to_owned(),
                    name: "clip.mp4".to_owned(),
                    duration: Some(10.0),
                    kind: puppetcat_project::model::MediaKind::Video,
                    width: None,
                    height: None,
                    frame_rate: None,
                    frame_rate_fraction: None,
                    video_codec: None,
                    audio_codec: None,
                    has_audio: false,
                },
            })
            .expect("adds media");
        let media = view.created_id.expect("media id");
        let view = agent
            .apply(Command::AddClip {
                media_id: media,
                track_id: "T1".to_owned(),
                start: 0.0,
            })
            .expect("adds clip");
        let clip = view.created_id.expect("clip id");
        (root, agent, clip)
    }

    #[test]
    fn layouts_save_apply_roundtrip_and_undo() {
        let (root, agent, clip) = project_with_clip("layouts");
        let corner = LayoutValues {
            scale: Some(0.3),
            offset_x: Some(0.35),
            offset_y: Some(0.35),
            ..Default::default()
        };
        agent
            .save_layout_template("corner", None, corner)
            .expect("saves");
        let selector = || ClipSelector {
            track_id: Some("T1".to_owned()),
            ..Default::default()
        };

        let dry = agent
            .apply_layout_template("corner", selector(), true)
            .expect("dry");
        assert_eq!((dry.committed, dry.changed), (false, 1));
        let done = agent
            .apply_layout_template("corner", selector(), false)
            .expect("applies");
        assert!(done.committed);
        let state = agent.get_state().unwrap();
        let styled = state
            .project
            .active()
            .clips
            .iter()
            .find(|c| c.id == clip)
            .unwrap();
        assert_eq!(styled.scale, 0.3);
        agent.undo().unwrap();
        let state = agent.get_state().unwrap();
        assert_eq!(state.project.active().clips[0].scale, 1.0);

        assert!(
            agent
                .apply_layout_template("nope", selector(), false)
                .is_err()
        );

        let file = root.join("layouts.json");
        assert_eq!(
            agent
                .export_layout_templates(&file.to_string_lossy(), false)
                .unwrap(),
            1
        );
        assert!(
            agent
                .export_layout_templates(&file.to_string_lossy(), false)
                .is_err()
        );
        agent.remove_layout_template("corner").unwrap();
        let names = agent
            .import_layout_templates(&file.to_string_lossy(), false)
            .unwrap();
        assert_eq!(names, vec!["corner".to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_export_preflight_rejects_bad_plans_before_rendering() {
        let (root, agent, _clip) = project_with_clip("batch");
        for (name, time) in [
            ("Hook start", 1.0),
            ("Hook end", 3.0),
            ("Tail start", 5.0),
            ("Tail end", 8.0),
        ] {
            agent
                .apply(Command::AddMarker {
                    time,
                    name: Some(name.to_owned()),
                    clip_id: None,
                })
                .unwrap();
        }
        let out = root.join("out");
        let request = |ranges: Vec<BatchRangeArg>, pair: bool| BatchRequest {
            ranges,
            pair_by_name: pair,
            template: "{index}-{name}".to_owned(),
            output_dir: out.to_string_lossy().into_owned(),
            crf: 18,
            preset: "medium".to_owned(),
            collision: "fail".to_owned(),
            head: 0.5,
            tail: 0.5,
            dry_run: true,
        };

        let plan = agent
            .start_batch_export(request(vec![], true))
            .expect("pairs by name");
        assert!(!plan.started);
        assert_eq!(plan.items.len(), 2);
        assert!(plan.items[0].output.ends_with("01-hook.mp4"));
        assert_eq!(plan.items[0].range, (0.5, 3.5));
        assert!(!out.exists(), "a dry run writes nothing");

        let range = |start, end| BatchRangeArg {
            start: Some(start),
            end: Some(end),
            ..Default::default()
        };
        assert!(
            agent
                .start_batch_export(request(vec![range(1.0, 5.0), range(4.0, 6.0)], false))
                .is_err(),
            "overlap"
        );
        assert!(
            agent
                .start_batch_export(request(vec![range(5.0, 2.0)], false))
                .is_err(),
            "reversed"
        );
        assert!(
            agent.start_batch_export(request(vec![], false)).is_err(),
            "nothing to export"
        );

        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("01-hook.mp4"), b"x").unwrap();
        assert!(
            agent.start_batch_export(request(vec![], true)).is_err(),
            "existing file"
        );
        let mut skipping = request(vec![], true);
        skipping.collision = "skip".to_owned();
        let plan = agent.start_batch_export(skipping).unwrap();
        assert!(plan.items[0].skip && !plan.items[1].skip);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ripple_delete_follows_its_policies_and_the_plan_reports_a_diff() {
        use serde_json::json;
        let (root, agent, first) = project_with_clip("ripple");
        let media = agent.get_state().unwrap().project.media[0].id.clone();
        let add = |start: f64| {
            agent
                .apply(Command::AddClip {
                    media_id: media.clone(),
                    track_id: "T1".to_owned(),
                    start,
                })
                .unwrap()
                .created_id
                .unwrap()
        };
        let second = add(10.0);
        let third = add(20.0);
        agent
            .apply(Command::AddMarker {
                time: 25.0,
                name: Some("free".to_owned()),
                clip_id: None,
            })
            .unwrap();
        let start_of = |id: &str| {
            agent
                .get_state()
                .unwrap()
                .project
                .active()
                .clips
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.start)
        };
        let marker_time = || agent.get_state().unwrap().project.active().markers[0].time;

        let revision = agent.get_state().unwrap().revision;
        let op = |marker: &str| json!({"op": "rippleDelete", "clipIds": [second.clone()], "markerPolicy": marker});
        let plan = agent
            .apply_edit_plan(revision, vec![op("shiftFree")], false, true)
            .expect("plan");
        assert_eq!(start_of(&second), None);
        assert_eq!(start_of(&first), Some(0.0));
        assert_eq!(start_of(&third), Some(10.0), "later clips close the gap");
        assert_eq!(marker_time(), 15.0, "free markers shift");
        assert!(
            plan.diff
                .iter()
                .any(|d| d.id == second && d.change == "removed")
        );
        let moved = plan
            .diff
            .iter()
            .find(|d| d.id == third)
            .expect("third changed");
        assert!(moved.fields.iter().any(|f| f.starts_with("start:")));

        // Undo restores everything, and a fixed marker policy leaves markers.
        agent.undo().unwrap();
        assert_eq!(start_of(&third), Some(20.0));
        let revision = agent.get_state().unwrap().revision;
        agent
            .apply_edit_plan(revision, vec![op("fixed")], false, true)
            .unwrap();
        assert_eq!(marker_time(), 25.0);

        // No ripple leaves the gap.
        agent.undo().unwrap();
        let revision = agent.get_state().unwrap().revision;
        let none =
            json!({"op": "rippleDelete", "clipIds": [second.clone()], "ripplePolicy": "none"});
        agent
            .apply_edit_plan(revision, vec![none], false, true)
            .unwrap();
        assert_eq!(start_of(&third), Some(20.0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ripple_delete_range_cuts_every_lane_and_keeps_linked_audio_paired() {
        use serde_json::json;
        let (root, agent, video) = project_with_clip("ripple-range");
        let media = agent.get_state().unwrap().project.media[0].id.clone();
        agent
            .apply(Command::RemoveMedia { media_id: media })
            .unwrap();
        let media = agent
            .apply(Command::AddMedia {
                item: puppetcat_project::commands::NewMedia {
                    path: "/nowhere/av.mp4".to_owned(),
                    name: "av.mp4".to_owned(),
                    duration: Some(10.0),
                    kind: puppetcat_project::model::MediaKind::Video,
                    width: None,
                    height: None,
                    frame_rate: None,
                    frame_rate_fraction: None,
                    video_codec: None,
                    audio_codec: None,
                    has_audio: true,
                },
            })
            .unwrap()
            .created_id
            .unwrap();
        let _ = video;
        let video = agent
            .apply(Command::AddClip {
                media_id: media,
                track_id: "T1".to_owned(),
                start: 0.0,
            })
            .unwrap()
            .created_id
            .unwrap();
        agent
            .apply(Command::DetachAudio {
                clip_id: video.clone(),
            })
            .unwrap();
        agent
            .apply(Command::AddMarker {
                time: 6.0,
                name: Some("free".to_owned()),
                clip_id: None,
            })
            .unwrap();

        let revision = agent.get_state().unwrap().revision;
        agent
            .apply_edit_plan(
                revision,
                vec![json!({"op": "rippleDeleteRange", "start": 2.0, "end": 4.0})],
                false,
                true,
            )
            .expect("plan");

        let state = agent.get_state().unwrap();
        let active = state.project.active();
        let mut spans: Vec<(String, f64, f64)> = active
            .clips
            .iter()
            .map(|c| (c.track_id.clone(), c.start, c.start + c.duration))
            .collect();
        spans.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        assert_eq!(spans.len(), 4, "two pieces on each lane: {spans:?}");
        for lane in spans.chunks(2) {
            assert_eq!((lane[0].1, lane[0].2), (0.0, 2.0), "{lane:?}");
            assert_eq!((lane[1].1, lane[1].2), (2.0, 8.0), "{lane:?}");
        }
        assert_eq!(active.markers[0].time, 4.0, "free marker follows");

        // Each audio piece is paired with the picture it plays with.
        for clip in active.clips.iter().filter(|c| c.detached_from.is_some()) {
            let parent = active
                .clips
                .iter()
                .find(|c| Some(&c.id) == clip.detached_from.as_ref())
                .expect("parent exists");
            assert_eq!(parent.start, clip.start, "paired with its own picture");
        }

        // One undo restores the whole cut.
        agent.undo().unwrap();
        let restored = agent.get_state().unwrap();
        assert_eq!(restored.project.active().clips.len(), 2);
        assert_eq!(restored.project.active().markers[0].time, 6.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A WAV of 8 kHz mono 16-bit sound: a tone for `tone` seconds, then
    /// silence for `gap`, then a tone again for `tone`.
    fn tone_gap_tone_wav(path: &std::path::Path, tone: f64, gap: f64) {
        let rate = 8000usize;
        let mut samples: Vec<i16> = Vec::new();
        let burst = |samples: &mut Vec<i16>| {
            for n in 0..(tone * rate as f64) as usize {
                let phase = n as f64 * 440.0 * std::f64::consts::TAU / rate as f64;
                samples.push((phase.sin() * 16000.0) as i16);
            }
        };
        burst(&mut samples);
        samples.extend(std::iter::repeat_n(0, (gap * rate as f64) as usize));
        burst(&mut samples);
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&(rate as u32).to_le_bytes());
        wav.extend_from_slice(&(rate as u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).expect("writes the wav");
    }

    #[test]
    fn remove_silence_cuts_the_gap_between_two_tones_as_one_undoable_edit() {
        let (root, agent, first) = project_with_clip("silence");
        agent
            .apply(Command::RemoveClips {
                clip_ids: vec![first],
            })
            .unwrap();
        let wav = root.join("speech.wav");
        tone_gap_tone_wav(&wav, 1.0, 1.5);
        let media = agent
            .apply(Command::AddMedia {
                item: puppetcat_project::commands::NewMedia {
                    path: wav.to_string_lossy().into_owned(),
                    name: "speech.wav".to_owned(),
                    duration: Some(3.5),
                    kind: puppetcat_project::model::MediaKind::Audio,
                    width: None,
                    height: None,
                    frame_rate: None,
                    frame_rate_fraction: None,
                    video_codec: None,
                    audio_codec: None,
                    has_audio: true,
                },
            })
            .unwrap()
            .created_id
            .unwrap();
        agent
            .apply(Command::AddClip {
                media_id: media,
                track_id: "T1".to_owned(),
                start: 0.0,
            })
            .unwrap();
        let duration = || agent.get_state().unwrap().project.active().duration();

        // A dry run reports the cut and leaves the project alone.
        let dry = agent
            .remove_silence(None, None, None, -35.0, 0.5, 0.1, Vec::new(), true)
            .expect("dry run");
        assert_eq!(dry.cuts.len(), 1, "{:?}", dry.cuts);
        assert!((dry.cuts[0].start - 1.1).abs() < 0.1, "{:?}", dry.cuts);
        assert!((dry.removed_seconds - 1.3).abs() < 0.15, "{dry:?}");
        assert!(!dry.plan.as_ref().expect("plan").committed);
        assert!((duration() - 3.5).abs() < 0.01);

        let done = agent
            .remove_silence(None, None, None, -35.0, 0.5, 0.1, Vec::new(), false)
            .expect("cuts");
        assert!(done.plan.expect("plan").committed);
        assert!(
            (duration() - (3.5 - done.removed_seconds)).abs() < 0.01,
            "the timeline closes by exactly what was cut"
        );

        // Nothing left to cut the second time round.
        let again = agent
            .remove_silence(None, None, None, -35.0, 0.5, 0.1, Vec::new(), false)
            .expect("second pass");
        assert!(again.cuts.is_empty() && again.plan.is_none());

        agent.undo().unwrap();
        assert!((duration() - 3.5).abs() < 0.01, "one undo restores it");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_scenes_finds_the_cuts_and_marks_them_on_the_timeline() {
        use puppetcat_core::frame::Frame;
        use puppetcat_core::time::{FrameRate, Rational};
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let (root, agent, first) = project_with_clip("scenes");
        agent
            .apply(Command::RemoveClips {
                clip_ids: vec![first],
            })
            .unwrap();
        // Three one-second shots, 10 fps: dark, light, mid-grey.
        let path = root.join("shots.mp4");
        let rate = FrameRate::new(Rational::from_int(10));
        let Ok(mut encoder) = Encoder::create(&path, 64, 36, rate, &EncodeOptions::default())
        else {
            let _ = std::fs::remove_dir_all(&root);
            return; // no ffmpeg here
        };
        for shade in [30u8, 220, 120] {
            for _ in 0..10 {
                let mut frame = Frame::black(64, 36);
                frame.fill([shade, shade, shade, 255]);
                encoder.write_frame(&frame).expect("writes");
            }
        }
        encoder.finish().expect("finishes");

        let media = agent
            .apply(Command::AddMedia {
                item: puppetcat_project::commands::NewMedia {
                    path: path.to_string_lossy().into_owned(),
                    name: "shots.mp4".to_owned(),
                    duration: Some(3.0),
                    kind: puppetcat_project::model::MediaKind::Video,
                    width: Some(64),
                    height: Some(36),
                    frame_rate: None,
                    frame_rate_fraction: None,
                    video_codec: None,
                    audio_codec: None,
                    has_audio: false,
                },
            })
            .unwrap()
            .created_id
            .unwrap();
        // Placed two seconds in, so source and timeline times differ.
        let clip = agent
            .apply(Command::AddClip {
                media_id: media.clone(),
                track_id: "T1".to_owned(),
                start: 2.0,
            })
            .unwrap()
            .created_id
            .unwrap();

        let found = agent
            .detect_scenes(Some(media), None, None, None, 0.15, 0.5, false)
            .expect("detects");
        let times: Vec<f64> = found.cuts.iter().map(|c| c.time).collect();
        assert_eq!(times.len(), 2, "{times:?}");
        assert!(
            (times[0] - 1.0).abs() < 0.11 && (times[1] - 2.0).abs() < 0.11,
            "{times:?}"
        );

        let marked = agent
            .detect_scenes(None, Some(clip), None, None, 0.15, 0.5, true)
            .expect("detects on the clip");
        assert_eq!(marked.markers_added, 2);
        assert!(
            (marked.cuts[0].time - 3.0).abs() < 0.11,
            "timeline time: {:?}",
            marked.cuts
        );
        let state = agent.get_state().unwrap();
        let markers = &state.project.active().markers;
        assert_eq!(markers.len(), 2);
        assert!((markers[0].time - 3.0).abs() < 0.11);

        agent.undo().unwrap();
        assert!(
            agent
                .get_state()
                .unwrap()
                .project
                .active()
                .markers
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn speech_tools_say_what_to_download_when_no_model_is_there() {
        let (root, agent, clip) = project_with_clip("speech");
        let status = agent.speech_status().expect("lists");
        for kind in ["transcriber", "voice"] {
            let models = status[kind]["models"].as_array().expect("models");
            assert!(!models.is_empty(), "{kind} models are listed");
            assert!(models.iter().all(|m| m["downloaded"] == false), "{kind}");
        }
        assert!(
            status["voice"]["voices"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
        );

        let caption = agent.caption_clip(&clip, None, None).unwrap_err();
        assert!(caption.contains("download_speech_model"), "{caption}");
        let voice = agent
            .generate_voice(VoiceRequest {
                text: Some("hello".to_owned()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(voice.contains("download_speech_model"), "{voice}");
        assert!(agent.download_speech_model("nonsense", "x").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_beats_finds_a_pulse_and_marks_it_on_the_timeline() {
        let (root, agent, first) = project_with_clip("beats");
        agent
            .apply(Command::RemoveClips {
                clip_ids: vec![first],
            })
            .unwrap();
        // 8 kHz mono: a 30 ms 1 kHz click every half second for 6 s.
        let rate = 8000usize;
        let mut samples = vec![0i16; rate * 6];
        for beat in 0..12 {
            let at = beat * rate / 2;
            for n in 0..(rate * 30 / 1000) {
                let phase = n as f64 * 1000.0 * std::f64::consts::TAU / rate as f64;
                samples[at + n] = (phase.sin() * 20000.0) as i16;
            }
        }
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for field in [
            16u32.to_le_bytes().to_vec(),
            1u16.to_le_bytes().to_vec(),
            1u16.to_le_bytes().to_vec(),
            (rate as u32).to_le_bytes().to_vec(),
            (rate as u32 * 2).to_le_bytes().to_vec(),
            2u16.to_le_bytes().to_vec(),
            16u16.to_le_bytes().to_vec(),
        ] {
            wav.extend_from_slice(&field);
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        let path = root.join("clicks.wav");
        std::fs::write(&path, wav).unwrap();
        let media = agent
            .apply(Command::AddMedia {
                item: puppetcat_project::commands::NewMedia {
                    path: path.to_string_lossy().into_owned(),
                    name: "clicks.wav".to_owned(),
                    duration: Some(6.0),
                    kind: puppetcat_project::model::MediaKind::Audio,
                    width: None,
                    height: None,
                    frame_rate: None,
                    frame_rate_fraction: None,
                    video_codec: None,
                    audio_codec: None,
                    has_audio: true,
                },
            })
            .unwrap()
            .created_id
            .unwrap();
        agent
            .apply(Command::AddClip {
                media_id: media,
                track_id: "T1".to_owned(),
                start: 0.0,
            })
            .unwrap();

        let found = agent
            .detect_beats(None, None, None, None, 0.5, true)
            .expect("detects");
        assert!(found.beats.len() >= 10, "{:?}", found.beats);
        for beat in &found.beats {
            let off = (beat / 0.5).fract().min(1.0 - (beat / 0.5).fract());
            assert!(off < 0.1, "{beat} is off the pulse");
        }
        assert_eq!(found.bpm, Some(120.0));
        assert_eq!(found.markers_added, found.beats.len());
        let markers = agent.get_state().unwrap().project.active().markers.len();
        assert_eq!(markers, found.beats.len());
        agent.undo().unwrap();
        assert!(
            agent
                .get_state()
                .unwrap()
                .project
                .active()
                .markers
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cut_to_beats_splits_one_clip_many_times_as_one_undoable_edit() {
        let (root, agent, clip) = project_with_clip("cut-to-beats");
        for (name, time) in [
            ("Beat 1", 2.0),
            ("Beat 2", 4.0),
            ("note", 5.0),
            ("Beat 3", 6.0),
        ] {
            agent
                .apply(Command::AddMarker {
                    time,
                    name: Some(name.to_owned()),
                    clip_id: None,
                })
                .unwrap();
        }

        let dry = agent
            .cut_to_beats(vec![clip.clone()], None, None, true)
            .expect("plans");
        assert_eq!((dry.beats_used, dry.splits), (3, 3));
        assert!(dry.plan.is_some_and(|plan| !plan.committed));
        assert_eq!(agent.get_state().unwrap().project.active().clips.len(), 1);

        let done = agent
            .cut_to_beats(vec![clip], Some(3.0), Some(7.0), false)
            .expect("cuts");
        assert_eq!((done.beats_used, done.splits), (2, 2));
        assert!(done.plan.is_some_and(|plan| plan.committed));
        let state = agent.get_state().unwrap();
        let clips = &state.project.active().clips;
        assert_eq!(clips.len(), 3);
        assert_eq!(
            clips.iter().map(|clip| clip.duration).collect::<Vec<_>>(),
            vec![4.0, 2.0, 4.0]
        );
        agent.undo().unwrap();
        assert_eq!(agent.get_state().unwrap().project.active().clips.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_health_check_says_which_renderer_the_agent_draws_with() {
        let (root, agent, _clip) = project_with_clip("renderer");
        let report = agent.health_check();
        let renderer = report
            .checks
            .iter()
            .find(|check| check.name == "renderer")
            .expect("a renderer check");
        assert!(matches!(renderer.code, "renderer_gpu" | "renderer_cpu"));
        assert!(renderer.ok, "no GPU is not a failure, only a slower path");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reopening_a_project_never_reuses_an_old_revision() {
        let (root, agent, _clip) = project_with_clip("epoch");
        let path = agent
            .get_state()
            .map(|_| ())
            .and(Ok::<_, String>(()))
            .and_then(|_| {
                agent
                    .list_recent_projects()
                    .first()
                    .map(|p| p.path.clone())
                    .ok_or("none".to_owned())
            })
            .unwrap();
        let before = agent.get_state().unwrap().revision;
        agent.close_project().unwrap();
        agent.open_project(&path).unwrap();
        assert_ne!(agent.get_state().unwrap().revision, before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ripple_trim_insert_and_gap_move_the_rest_of_the_timeline() {
        use serde_json::json;
        let (root, agent, first) = project_with_clip("ripple-edits");
        let media = agent.get_state().unwrap().project.media[0].id.clone();
        let second = agent
            .apply(Command::AddClip {
                media_id: media.clone(),
                track_id: "T1".to_owned(),
                start: 10.0,
            })
            .unwrap()
            .created_id
            .unwrap();
        agent
            .apply(Command::AddMarker {
                time: 12.0,
                name: Some("free".to_owned()),
                clip_id: None,
            })
            .unwrap();
        let clip = |id: &str| {
            agent
                .get_state()
                .unwrap()
                .project
                .active()
                .clips
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .unwrap()
        };
        let run = |op: serde_json::Value| {
            let revision = agent.get_state().unwrap().revision;
            agent
                .apply_edit_plan(revision, vec![op], false, true)
                .expect("plan")
        };

        // Shortening the tail of the first clip pulls the second one in.
        run(json!({"op": "rippleTrim", "clipId": first, "edge": "end", "delta": -4.0}));
        assert_eq!(clip(&first).duration, 6.0);
        assert_eq!(clip(&second).start, 6.0);
        assert_eq!(
            agent.get_state().unwrap().project.active().markers[0].time,
            8.0
        );

        // Trimming the head keeps the clip in place and still closes up.
        run(json!({"op": "rippleTrim", "clipId": first, "edge": "start", "delta": 1.0}));
        assert_eq!(clip(&first).start, 0.0);
        assert_eq!(clip(&first).duration, 5.0);
        assert_eq!(clip(&second).start, 5.0);

        // Inserting a 10s clip at 5 pushes the second one out by 10.
        let inserted = run(
            json!({"op": "rippleInsert", "mediaId": media, "trackId": "T1", "start": 5.0, "ref": "new"}),
        );
        let new = inserted.refs["new"].clone();
        assert_eq!(clip(&new).start, 5.0);
        assert_eq!(clip(&second).start, 15.0);

        // A gap on the selected lane, and an error when no lane is named.
        run(json!({"op": "insertGap", "at": 15.0, "duration": 2.0, "trackIds": ["T1"]}));
        assert_eq!(clip(&second).start, 17.0);
        let revision = agent.get_state().unwrap().revision;
        let bad = json!({"op": "insertGap", "at": 0.0, "duration": 1.0});
        assert!(
            agent
                .apply_edit_plan(revision, vec![bad], false, true)
                .is_err()
        );

        // ripplePolicy none trims without moving anything.
        run(
            json!({"op": "rippleTrim", "clipId": first, "edge": "end", "delta": -1.0, "ripplePolicy": "none"}),
        );
        assert_eq!(clip(&second).start, 17.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ripple_trim_keeps_linked_audio_in_step_unless_told_otherwise() {
        use serde_json::json;
        let (root, agent, video) = project_with_clip("ripple-links");
        // Give the media audio so it can be detached.
        let media = agent.get_state().unwrap().project.media[0].id.clone();
        agent
            .apply(Command::RemoveMedia {
                media_id: media.clone(),
            })
            .unwrap();
        let new_media = |path: &str| puppetcat_project::commands::NewMedia {
            path: path.to_owned(),
            name: "av.mp4".to_owned(),
            duration: Some(10.0),
            kind: puppetcat_project::model::MediaKind::Video,
            width: None,
            height: None,
            frame_rate: None,
            frame_rate_fraction: None,
            video_codec: None,
            audio_codec: None,
            has_audio: true,
        };
        let _ = video;
        let media = agent
            .apply(Command::AddMedia {
                item: new_media("/nowhere/av.mp4"),
            })
            .unwrap()
            .created_id
            .unwrap();
        let video = agent
            .apply(Command::AddClip {
                media_id: media.clone(),
                track_id: "T1".to_owned(),
                start: 0.0,
            })
            .unwrap()
            .created_id
            .unwrap();
        let after = agent
            .apply(Command::AddClip {
                media_id: media,
                track_id: "T1".to_owned(),
                start: 10.0,
            })
            .unwrap()
            .created_id
            .unwrap();
        agent
            .apply(Command::DetachAudio {
                clip_id: video.clone(),
            })
            .unwrap();
        let state = agent.get_state().unwrap();
        let audio = state
            .project
            .active()
            .clips
            .iter()
            .find(|c| c.detached_from.as_deref() == Some(video.as_str()))
            .expect("detached audio")
            .id
            .clone();
        let clip = |id: &str| {
            agent
                .get_state()
                .unwrap()
                .project
                .active()
                .clips
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .unwrap()
        };

        let revision = agent.get_state().unwrap().revision;
        let op = json!({"op": "rippleTrim", "clipId": video, "edge": "end", "delta": -2.0, "ripplePolicy": "selectedTracks"});
        agent
            .apply_edit_plan(revision, vec![op], false, true)
            .unwrap();
        assert_eq!(clip(&video).duration, 8.0);
        assert_eq!(
            clip(&audio).duration,
            8.0,
            "linked audio is trimmed with its video"
        );
        assert_eq!(clip(&after).start, 8.0);

        agent.undo().unwrap();
        let revision = agent.get_state().unwrap().revision;
        let op = json!({"op": "rippleTrim", "clipId": video, "edge": "end", "delta": -2.0, "linkPolicy": "explicit"});
        agent
            .apply_edit_plan(revision, vec![op], false, true)
            .unwrap();
        assert_eq!(
            clip(&audio).duration,
            10.0,
            "explicit leaves the partner alone"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
