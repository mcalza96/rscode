//! The quick diff of each visible text file (quickDiffService.ts, quickDiffModel.ts, quickDiffDecorator.ts): every quick
//! diff provider whose root holds the file names an original (the source controls' primary and secondary ones and
//! the extensions' `registerQuickDiffProvider` ones of MainThreadQuickDiff); the diffs against them draw in the
//! gutter, the overview ruler and the minimap.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use gpui::{Bounds, Context, Div, Rgba, Task, canvas, div, fill, point, prelude::*, px, size};
use serde_json::{Value, json};

use super::EditorMetrics;
use crate::commands::Outcome;
use crate::diff_editor::Side;
use crate::editor::OpenEditor;
use crate::workbench::Workbench;
use crate::workbench::host_requests::uri_parts;
use crate::workbench::transition::{Transition, next_frame, toggle};

/// quickDiffModel.ts `options.maxComputationTimeMs`.
const MAX_COMPUTATION_TIME_MS: u64 = 1000;

/// quickDiffModel.ts `_diffDelayer`, a `ThrottledDelayer(200)`: an edit diffs the model again 200 ms after the last
/// one, not on the frame that draws it.
const DIFF_DELAY: Duration = Duration::from_millis(200);

/// quickDiffModel.ts fixes the algorithm independently of the diff editor setting.
fn quick_diff_options(ignore_trim_whitespace: bool) -> diff::DiffOptions {
    diff::DiffOptions { ignore_trim_whitespace, max_computation_time_ms: MAX_COMPUTATION_TIME_MS, ..Default::default() }
}

/// quickDiffService.ts `QuickDiffService.STORAGE_KEY` (profile scope).
const HIDDEN_PROVIDERS_KEY: &str = "workbench.scm.quickDiffProviders.hidden";

/// quickDiff.ts `ChangeType`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChangeKind {
    Modify,
    Add,
    Delete,
}

/// quickDiff.ts `QuickDiffProviderKind`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum QuickDiffKind {
    Primary,
    Secondary,
    Contributed,
}

/// Where a provider's `getOriginalResource` goes.
#[derive(Clone, Debug, PartialEq)]
enum Source {
    /// A source control's quick diff (`$provideOriginalResource`) or secondary one (`$provideSecondaryOriginalResource`).
    Scm(u64),
    /// `$registerQuickDiffProvider` of MainThreadQuickDiff, with its document selector.
    Contributed(u64, Value),
}

/// quickDiff.ts `QuickDiffProvider`.
#[derive(Clone, Debug, PartialEq)]
struct Provider {
    id: String,
    label: String,
    root: Option<PathBuf>,
    kind: QuickDiffKind,
    source: Source,
}

/// quickDiff.ts `QuickDiff`: a provider that named an original, its content loaded as a model.
#[derive(Clone, Debug, PartialEq)]
pub struct QuickDiff {
    pub id: String,
    pub label: String,
    pub kind: QuickDiffKind,
    pub original: Side,
}

/// A change as `toLineChanges` gives it (`IChange`): 1-based modified lines, `end` 0 for a deletion after
/// `start`; the original lines likewise, `original_end` 0 for an insertion after `original_start`. `provider`
/// indexes the entry's quick diffs; `modified` is `change2.modified`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuickDiffChange {
    pub kind: ChangeKind,
    pub start: usize,
    pub end: usize,
    pub original_start: usize,
    pub original_end: usize,
    pub provider: usize,
    pub modified: diff::LineRange,
}

/// One modified model's quick diff model.
#[derive(Default)]
pub(super) struct Entry {
    pub(super) quick_diffs: Vec<QuickDiff>,
    /// The quick diff generation the originals are for; a newer one asks again.
    pub(super) generation: Option<u64>,
    pub(super) pending: bool,
    /// The versions of the originals, then of the modified model, the changes are for.
    pub(super) versions: Vec<u32>,
    /// `changes`: the primary and contributed changes and the secondary ones that differ from the primary's, sorted.
    pub(super) changes: Vec<QuickDiffChange>,
    /// `allChanges`: with the secondary changes the primary ones repeat, as the API sees them.
    pub(super) all_changes: Vec<QuickDiffChange>,
    /// `changesVersionId`: the modified version the changes are for.
    pub(super) changes_version: u32,
    /// The changes as their decorations show them (quickDiffDecorator.ts sets decorations from `changes`, and the
    /// model moves them with each edit): `changes` moved through the edits since their diff (`follow_edits`).
    /// `changes` themselves stay as the diff found them, as quickDiffModel.ts `changes` do, for the peek, the gutter
    /// clicks and the API.
    pub(super) shown: Vec<QuickDiffChange>,
    /// Each shown change's decoration range, its start and end edges as the edits since the diff left them
    /// (`mark_edges`): the lines of `shown` come from them, the columns keep where the next edit moves them.
    pub(super) shown_edges: Vec<(crate::editor::Position, crate::editor::Position)>,
    /// The modified version `shown` has followed the edits to.
    pub(super) shown_version: u32,
    /// `_diffDelayer`: the diff that waits for the edits to stop, with the modified version that started it.
    pub(super) diff_soon: Option<(u32, Task<()>)>,
}

/// What `diff_waiting_quick_diff` found: the changes were of the text as it is, it diffed the text, or it could not,
/// as the originals are asked for again, and the changes are from before an edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refresh {
    Current,
    Diffed,
    Blocked,
}

#[derive(Default)]
pub struct QuickDiffs {
    pub(super) entries: HashMap<(String, PathBuf), Entry>,
    /// The quick diff peek of the active editor (`QuickDiffEditorController.widget`).
    pub(super) widget: Option<super::quick_diff_widget::PeekWidget>,
    /// Bumped on every source control or provider change, so the originals are asked for again.
    pub generation: u64,
    /// `$registerQuickDiffProvider` providers by handle.
    contributed: Vec<(u64, Provider)>,
    /// `$createSourceControlDiffInformation`: the model each handle follows and the last state it heard of.
    diff_information: HashMap<u64, ((String, PathBuf), Option<Value>)>,
    /// `$acceptEditorDiffInformation`: what each text editor the host has last heard of.
    editor_diff_information: HashMap<String, Value>,
    /// `hiddenQuickDiffProviders`, read from profile storage once.
    hidden: Option<HashSet<String>>,
    /// The glyph under the pointer, by model id and line index, and the widths growing or shrinking back.
    pub(super) hovered_glyph: Option<(u32, usize)>,
    glyph_widths: std::cell::RefCell<HashMap<(u32, usize), Transition<1>>>,
}

/// `toLineChanges` of the diff's mappings, for the quick diff `provider`.
pub fn line_changes(diff: &diff::LinesDiff, provider: usize) -> Vec<QuickDiffChange> {
    let mut changes = Vec::new();
    for change in &diff.changes {
        let (original, modified) = (change.original, change.modified);
        let (original_start, original_end) = if original.is_empty() { (original.start - 1, 0) } else { (original.start, original.end - 1) };
        let (start, end) = if modified.is_empty() { (modified.start - 1, 0) } else { (modified.start, modified.end - 1) };
        let kind = match (original.is_empty(), modified.is_empty()) {
            (true, _) => ChangeKind::Add,
            (_, true) => ChangeKind::Delete,
            _ => ChangeKind::Modify,
        };
        changes.push(QuickDiffChange { kind, start, end, original_start, original_end, provider, modified });
    }
    changes
}

/// quickDiff.ts `compareChanges`.
fn compare_changes(a: &QuickDiffChange, b: &QuickDiffChange) -> std::cmp::Ordering {
    (a.start, a.end, a.original_start, a.original_end).cmp(&(b.start, b.end, b.original_start, b.original_end))
}

/// `LineRange.intersectsOrTouches`.
fn touches(a: diff::LineRange, b: diff::LineRange) -> bool {
    a.start <= b.end && b.start <= a.end
}

/// quickDiffModel.ts `diff`: the changes of every quick diff against `modified`; a secondary change that repeats a
/// primary one (same modified lines, same original length and text) goes only into `all_changes`.
fn compute_changes(quick_diffs: &[(QuickDiffKind, &[String])], modified: &[String], options: diff::DiffOptions) -> (Vec<QuickDiffChange>, Vec<QuickDiffChange>) {
    let primary = quick_diffs.iter().position(|(kind, _)| *kind == QuickDiffKind::Primary);
    let mut diffs: Vec<QuickDiffChange> = Vec::new();
    let mut secondary_diffs = Vec::new();
    for (index, (kind, original)) in quick_diffs.iter().enumerate() {
        let computed = diff::compute_diff(original, modified, options);
        for (change, mapping) in line_changes(&computed, index).into_iter().zip(&computed.changes) {
            if let (Some(primary), QuickDiffKind::Secondary) = (primary, kind) {
                let repeated = diffs.iter().find(|other| other.provider == primary && other.modified == mapping.modified && original_len(other) == mapping.original.len());
                let same_text = repeated.is_some_and(|other| original_lines(quick_diffs[primary].1, other) == &original[mapping.original.start - 1..mapping.original.end - 1]);
                if same_text {
                    secondary_diffs.push(change);
                    continue;
                }
            }
            diffs.push(change);
        }
    }
    diffs.sort_by(compare_changes);
    let mut all: Vec<QuickDiffChange> = diffs.iter().copied().chain(secondary_diffs).collect();
    all.sort_by(compare_changes);
    (diffs, all)
}

/// diffEditorWidget.ts `toLineChanges` of one mapping: an `ILineChange`, an empty side as the line before it and 0.
fn line_change(mapping: &diff::LineRangeMapping) -> Value {
    let side = |range: diff::LineRange| if range.is_empty() { (range.start - 1, 0) } else { (range.start, range.end - 1) };
    let ((original_start, original_end), (modified_start, modified_end)) = (side(mapping.original), side(mapping.modified));
    let inner = mapping.inner_changes.as_ref().filter(|_| !mapping.original.is_empty() && !mapping.modified.is_empty());
    let mut line_change = json!({
        "originalStartLineNumber": original_start, "originalEndLineNumber": original_end,
        "modifiedStartLineNumber": modified_start, "modifiedEndLineNumber": modified_end,
    });
    if let Some(inner) = inner {
        let char_change = |change: &diff::RangeMapping| {
            let (original, modified) = (change.original, change.modified);
            json!({
                "originalStartLineNumber": original.start.line, "originalStartColumn": original.start.column,
                "originalEndLineNumber": original.end.line, "originalEndColumn": original.end.column,
                "modifiedStartLineNumber": modified.start.line, "modifiedStartColumn": modified.start.column,
                "modifiedEndLineNumber": modified.end.line, "modifiedEndColumn": modified.end.column,
            })
        };
        line_change["charChanges"] = inner.iter().map(char_change).collect();
    }
    line_change
}

/// An `ITextEditorChange`: `[originalStart, originalEndExclusive, modifiedStart, modifiedEndExclusive]`.
fn api_change(change: &QuickDiffChange) -> Value {
    let original_start = change.original_start + usize::from(change.original_end == 0);
    json!([original_start, original_start + original_len(change), change.modified.start, change.modified.end])
}

fn original_len(change: &QuickDiffChange) -> usize {
    if change.original_end == 0 { 0 } else { change.original_end - change.original_start + 1 }
}

fn original_lines<'a>(lines: &'a [String], change: &QuickDiffChange) -> &'a [String] {
    if change.original_end == 0 { &[] } else { &lines[change.original_start - 1..change.original_end] }
}

/// quickDiffService.ts `createProviderComparer` with `providerComparer`: providers whose root holds the file first,
/// then primary, secondary, contributed.
fn sort_providers(providers: &mut [Provider]) {
    let rank = |provider: &Provider| {
        let kind = match provider.kind {
            QuickDiffKind::Primary => 0,
            QuickDiffKind::Secondary => 1,
            QuickDiffKind::Contributed => 2,
        };
        (provider.root.is_none(), kind)
    };
    providers.sort_by_key(rank);
}

impl Workbench {
    pub(in crate::workbench) fn register_quick_diff_visibility_commands(&mut self) {
        self.commands.register("_quickDiff.toggleProviderVisibility", |workbench, args, _, cx| {
            if let Some(id) = args.first().and_then(Value::as_str) {
                workbench.toggle_quick_diff_provider_visibility(id);
            }
            cx.notify();
            Outcome::done()
        });
    }

    /// `MainThreadQuickDiff` requests.
    pub(crate) fn handle_quick_diff_request(&mut self, method: &str, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let handle = args.first().and_then(Value::as_u64).unwrap_or_default();
        match method {
            // `$registerQuickDiffProvider(handle, selector, id, label, rootUri)`.
            "$registerQuickDiffProvider" => {
                let text = |index: usize| args.get(index).and_then(Value::as_str).unwrap_or_default().to_string();
                let root = args.get(4).and_then(|uri| uri_parts(uri).ok()).map(|(_, path)| path);
                let selector = args.get(1).cloned().unwrap_or(Value::Null);
                let provider = Provider { id: text(2), label: text(3), root, kind: QuickDiffKind::Contributed, source: Source::Contributed(handle, selector) };
                self.quick_diffs.contributed.push((handle, provider));
            }
            "$unregisterQuickDiffProvider" => self.quick_diffs.contributed.retain(|(registered, _)| *registered != handle),
            "$createSourceControlDiffInformation" => {
                let Some((scheme, path)) = args.get(1).and_then(|uri| uri_parts(uri).ok()) else { return Outcome::done() };
                self.quick_diffs.diff_information.insert(handle, ((scheme.to_string(), path), None));
                self.send_diff_information();
                return Outcome::done();
            }
            "$disposeSourceControlDiffInformation" => {
                self.quick_diffs.diff_information.remove(&handle);
                return Outcome::done();
            }
            _ => return Outcome::done(),
        }
        self.quick_diffs.generation += 1;
        cx.notify();
        Outcome::done()
    }

    /// `quickDiffService.providers` for a file: the source controls' and the extensions' providers whose root holds
    /// it, in `createProviderComparer` order.
    fn quick_diff_providers(&self, scheme: &str, path: &std::path::Path) -> Vec<Provider> {
        let mut providers = Vec::new();
        for provider in &self.scm.model.providers {
            let root = provider.root_uri["path"].is_string().then(|| PathBuf::from(crate::uri::json_fs_path(&provider.root_uri)));
            let features = [(provider.has_quick_diff_provider, QuickDiffKind::Primary, "quickDiffProvider", &provider.quick_diff_label), (provider.has_secondary_quick_diff_provider, QuickDiffKind::Secondary, "secondaryQuickDiffProvider", &provider.secondary_quick_diff_label)];
            for (enabled, kind, suffix, label) in features {
                if enabled {
                    let label = label.clone().unwrap_or_else(|| provider.label.clone());
                    providers.push(Provider { id: format!("{}.{suffix}", provider.id), label, root: root.clone(), kind, source: Source::Scm(provider.handle) });
                }
            }
        }
        providers.extend(self.quick_diffs.contributed.iter().map(|(_, provider)| provider.clone()));
        // `isEqualOrParent(uri, provider.rootUri)`; a source control root is a file URI.
        providers.retain(|provider| provider.root.as_ref().is_none_or(|root| scheme == "file" && path.starts_with(root)));
        sort_providers(&mut providers);
        providers
    }

    /// quickDiffModel.ts `triggerDiff` for every visible text file, which mainThreadEditors.ts holds a quick diff model
    /// of whatever `scm.diffDecorations` says: asks the providers for their originals once per generation, then diffs
    /// the models whenever a version moves.
    pub(in crate::workbench) fn update_quick_diff(&mut self, cx: &mut Context<Self>) {
        // Every group's tabs and models: a diff or merge editor's model is not the tab entry's own.
        let open: Vec<(String, PathBuf)> = self.editors.all_editors().map(|model| (model.document().scheme.clone(), model.document().path.clone())).collect();
        let followed: Vec<(String, PathBuf)> = self.quick_diffs.diff_information.values().map(|(key, _)| key.clone()).collect();
        self.quick_diffs.entries.retain(|key, _| open.contains(key) || followed.contains(key));
        self.follow_quick_diff_widget(None, cx);
        let mut keys = Vec::new();
        for editor in self.visible_code_editors() {
            let key = match self.diff_of_side(editor) {
                Some(diff) => (diff.modified.scheme.clone(), diff.modified.path.clone()),
                None => (editor.document().scheme.clone(), editor.document().path.clone()),
            };
            if crate::editor::on_disk(&key.0) && !keys.contains(&key) {
                keys.push(key);
            }
        }
        for key in followed {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        for key in keys {
            self.update_quick_diff_of(key, cx);
        }
        self.send_editor_diff_information();
    }

    /// The code editor each editor group shows.
    fn visible_code_editors(&self) -> impl Iterator<Item = &OpenEditor> {
        self.editors.column_ids().into_iter().filter_map(|id| self.editors.group_active(id).map(|(editor, _)| editor))
    }

    /// The diff editor (`listDiffEditors`) whose original or modified side `editor` is.
    fn diff_of_side(&self, editor: &OpenEditor) -> Option<&crate::diff_editor::DiffInput> {
        self.editors.diffs.values().find(|diff| [&diff.original_editor, &diff.modified_editor].into_iter().flatten().any(|side| side.model_id == editor.model_id))
    }

    /// mainThreadEditors.ts `handleTextEditorAdded`: each text editor's diff information, sent when it changed.
    fn send_editor_diff_information(&mut self) {
        let mut sent = HashMap::new();
        for id in self.host.editor_ids() {
            let information = self.editor_diff_information(id);
            if self.quick_diffs.editor_diff_information.get(id) != Some(&information) {
                self.host.send("ExtHostEditors", "$acceptEditorDiffInformation", vec![json!(id), information.clone()]);
            }
            sent.insert(id.clone(), information);
        }
        self.quick_diffs.editor_diff_information = sent;
    }

    /// mainThreadEditors.ts `_getTextEditorDiffInformation`: a diff editor's side has the diff editor's changes, then
    /// the modified file's non-primary quick diffs; a text editor has every quick diff of its file; `null` for a model
    /// that is not a text file (a cell, the Output view, an untitled file).
    fn editor_diff_information(&self, id: &str) -> Value {
        let Some(editor) = self.visible_code_editors().find(|editor| crate::host_sync::snapshot_id(editor) == id) else { return Value::Null };
        let diff = self.diff_of_side(editor);
        let (scheme, path) = match diff {
            Some(diff) => (&diff.modified.scheme, &diff.modified.path),
            None => (&editor.document().scheme, &editor.document().path),
        };
        if !crate::editor::on_disk(scheme) {
            return Value::Null;
        }
        let modified = crate::editor::uri_value(scheme, path);
        let entry = self.quick_diffs.entries.get(&(scheme.clone(), path.clone()));
        let mut information = Vec::new();
        if let Some(diff) = diff {
            let version = diff.diff.as_ref().map(|computed| computed.versions.1);
            let version = version.or_else(|| self.editors.model(scheme, path).map(|model| model.text_model().version_id)).unwrap_or_default();
            let changes: Vec<Value> = diff.diff.iter().flat_map(|computed| &computed.diff.changes).map(|change| json!([change.original.start, change.original.end, change.modified.start, change.modified.end])).collect();
            let original = crate::editor::uri_value(&diff.original.scheme, &diff.original.path);
            information.push(json!({ "documentVersion": version, "original": original, "modified": modified, "changes": changes }));
        }
        let Some(entry) = entry else { return Value::Array(information) };
        for (index, quick_diff) in entry.quick_diffs.iter().enumerate() {
            if diff.is_some() && quick_diff.kind == QuickDiffKind::Primary {
                continue;
            }
            let changes: Vec<Value> = entry.all_changes.iter().filter(|change| change.provider == index).map(api_change).collect();
            let original = crate::editor::uri_value(&quick_diff.original.scheme, &quick_diff.original.path);
            information.push(json!({ "documentVersion": entry.changes_version, "original": original, "modified": modified, "changes": changes }));
        }
        Value::Array(information)
    }

    /// mainThreadEditors.ts `$getDiffInformation`: a diff editor side's `getLineChanges`, else the primary quick diff's
    /// changes of the editor's file, as `IChange`s.
    pub(crate) fn editor_line_changes(&self, id: &str) -> Result<Value, Value> {
        let Some(editor) = self.visible_code_editors().find(|editor| crate::host_sync::snapshot_id(editor) == id) else {
            // A cell or the Output view: a code editor without a text file's quick diff.
            return match self.host.editor_ids().iter().any(|known| known == id) {
                true => Ok(json!([])),
                false => Err(exthost::main_thread::serialized_error("No such TextEditor")),
            };
        };
        if let Some(diff) = self.diff_of_side(editor) {
            return Ok(diff.diff.as_ref().map_or(json!([]), |computed| computed.diff.changes.iter().map(line_change).collect()));
        }
        let Some(entry) = self.quick_diffs.entries.get(&(editor.document().scheme.clone(), editor.document().path.clone())) else { return Ok(json!([])) };
        let primary = entry.quick_diffs.iter().position(|quick_diff| quick_diff.kind == QuickDiffKind::Primary);
        Ok(entry.changes.iter().filter(|change| Some(change.provider) == primary).map(super::quick_diff_widget::change_json).collect())
    }

    /// quickDiffModel.ts `triggerDiff` of one model. The first diff against the originals, and the one after an
    /// original changed, run at once. An edit of the modified model moves the changes with it (`follow_edits`), and
    /// the model is diffed `DIFF_DELAY` after its last edit (`_diffDelayer`).
    fn update_quick_diff_of(&mut self, key: (String, PathBuf), cx: &mut Context<Self>) {
        let generation = self.quick_diffs.generation;
        let entry = self.quick_diffs.entries.entry(key.clone()).or_default();
        if entry.pending {
            return;
        }
        let entry = &self.quick_diffs.entries[&key];
        let originals_loaded = entry.quick_diffs.iter().all(|quick_diff| self.editors.model(&quick_diff.original.scheme, &quick_diff.original.path).is_some());
        if entry.generation != Some(generation) || !originals_loaded {
            self.quick_diffs.entries.get_mut(&key).expect("inserted above").pending = true;
            return self.request_original_resources(key, generation, cx);
        }
        let Some(versions) = self.quick_diff_versions(&key) else { return };
        if versions == entry.versions {
            return;
        }
        let originals = versions.len() - 1;
        let edited = entry.versions.len() == versions.len() && entry.versions[..originals] == versions[..originals];
        // An edit the log cannot replay is diffed at once.
        if !edited || !self.follow_quick_diff_edits(&key) {
            return self.diff_quick_diff_of(&key, versions, true, cx);
        }
        let version = versions[originals];
        let entry = self.quick_diffs.entries.get_mut(&key).expect("found above");
        if entry.diff_soon.as_ref().is_some_and(|(waiting, _)| *waiting == version) {
            return;
        }
        // `Delayer.trigger`: a newer version starts the wait again.
        let waiting = key.clone();
        let task = cx.spawn(async move |workbench, cx| {
            cx.background_executor().timer(DIFF_DELAY).await;
            let _ = workbench.update(cx, |workbench, cx| workbench.quick_diff_delay_elapsed(waiting, cx));
        });
        entry.diff_soon = Some((version, task));
    }

    /// The versions of the model's originals, then of the model itself; `None` while one of them is not loaded.
    fn quick_diff_versions(&self, key: &(String, PathBuf)) -> Option<Vec<u32>> {
        let entry = self.quick_diffs.entries.get(key)?;
        let mut versions = Vec::new();
        for quick_diff in &entry.quick_diffs {
            versions.push(self.editors.model(&quick_diff.original.scheme, &quick_diff.original.path)?.text_model().version_id);
        }
        versions.push(self.editors.model(&key.0, &key.1)?.text_model().version_id);
        Some(versions)
    }

    /// `_diffDelayer`'s task: no edit came for `DIFF_DELAY`, so the model is diffed and the editors that show it draw
    /// its changes. Originals still being asked for diff the model when they answer.
    fn quick_diff_delay_elapsed(&mut self, key: (String, PathBuf), cx: &mut Context<Self>) {
        let generation = self.quick_diffs.generation;
        let Some(entry) = self.quick_diffs.entries.get_mut(&key) else { return };
        entry.diff_soon = None;
        if entry.pending || entry.generation != Some(generation) {
            return;
        }
        let Some(versions) = self.quick_diff_versions(&key) else { return };
        self.diff_quick_diff_of(&key, versions, true, cx);
        let model_id = self.editors.model(&key.0, &key.1).map(|editor| editor.model_id);
        self.notify_editor_parts(model_id, cx);
    }

    /// An action on the changes of the active editor's model, or with `active` false the pane editor's (a gutter
    /// click, going to a change, the peek and its actions), finds those of its text as it is: an edit still waiting
    /// for `DIFF_DELAY`, or not yet drawn, is diffed first, so the action goes where the gutter draws. The peek stays
    /// on the change it showed (`keep_quick_diff_widget`), for the action to step from. quickDiffModel.ts acts on the
    /// last diff's `changes`, which Monaco clamps to the model.
    pub(super) fn diff_waiting_quick_diff(&mut self, active: bool, cx: &mut Context<Self>) -> Refresh {
        let editor = if active { self.editors.active() } else { self.editors.pane_editor() };
        let Some((key, model_id)) = editor.map(|editor| ((editor.document().scheme.clone(), editor.document().path.clone()), editor.model_id)) else { return Refresh::Current };
        let generation = self.quick_diffs.generation;
        let Some(entry) = self.quick_diffs.entries.get(&key) else { return Refresh::Current };
        let versions = self.quick_diff_versions(&key);
        if versions.as_ref() == Some(&entry.versions) {
            return Refresh::Current;
        }
        // The originals are asked for again, or one is not loaded: the changes are from before the edit.
        let Some(versions) = versions.filter(|_| !entry.pending && entry.generation == Some(generation)) else { return Refresh::Blocked };
        self.diff_quick_diff_of(&key, versions, false, cx);
        self.notify_editor_parts(Some(model_id), cx);
        Refresh::Diffed
    }

    /// With `follow_widget` false the peek stays on the change it showed (`diff_waiting_quick_diff`).
    /// Only the peek of this model follows the new changes: a diff that waited for its edit can run while another
    /// file's peek is open.
    fn diff_quick_diff_of(&mut self, key: &(String, PathBuf), versions: Vec<u32>, follow_widget: bool, cx: &mut Context<Self>) {
        let Some(changes) = self.compute_quick_diff_of(key) else { return };
        let (changes, all_changes) = changes;
        let changes_version = versions[versions.len() - 1];
        let entry = self.quick_diffs.entries.get_mut(key).expect("diffed above");
        entry.versions = versions;
        entry.all_changes = all_changes;
        entry.changes_version = changes_version;
        entry.shown_edges = changes.iter().map(mark_edges).collect();
        entry.shown = changes.clone();
        entry.shown_version = changes_version;
        entry.diff_soon = None;
        let old_changes = std::mem::replace(&mut entry.changes, changes);
        self.send_diff_information();
        let model_id = self.editors.model(&key.0, &key.1).map(|model| model.model_id);
        if self.quick_diffs.widget.as_ref().is_none_or(|widget| Some(widget.model_id) != model_id) {
            return;
        }
        match follow_widget {
            true => self.follow_quick_diff_widget(Some(old_changes), cx),
            false => self.keep_quick_diff_widget(&old_changes, cx),
        }
    }

    /// `compute_changes` of the model's current text against its loaded originals; `None` while one is not loaded.
    fn compute_quick_diff_of(&self, key: &(String, PathBuf)) -> Option<(Vec<QuickDiffChange>, Vec<QuickDiffChange>)> {
        let entry = self.quick_diffs.entries.get(key)?;
        let modified = self.editors.model(&key.0, &key.1)?;
        let mut originals = Vec::new();
        for quick_diff in &entry.quick_diffs {
            originals.push((quick_diff.kind, self.editors.model(&quick_diff.original.scheme, &quick_diff.original.path)?));
        }
        let ignore_trim_whitespace = match self.setting("scm.diffDecorationsIgnoreTrimWhitespace").as_str() {
            Some("inherit") => self.setting("diffEditor.ignoreTrimWhitespace") != json!(false),
            Some("true") => true,
            _ => false,
        };
        let documents: Vec<_> = originals.iter().map(|(kind, original)| (*kind, original.document())).collect();
        let inputs: Vec<(QuickDiffKind, &[String])> = documents.iter().map(|(kind, document)| (*kind, document.lines.as_slice())).collect();
        Some(compute_changes(&inputs, &modified.document().lines, quick_diff_options(ignore_trim_whitespace)))
    }

    /// The shown changes follow the edits made since they were last moved (`follow_edits`); false when the model's
    /// log no longer holds all of those edits, which leaves them to the next diff.
    fn follow_quick_diff_edits(&mut self, key: &(String, PathBuf)) -> bool {
        let Some(modified) = self.editors.model(&key.0, &key.1) else { return false };
        let Some(entry) = self.quick_diffs.entries.get_mut(key) else { return false };
        let model = modified.text_model();
        let Some(edits) = model.edits_since(entry.shown_version) else { return false };
        follow_edits(&mut entry.shown, &mut entry.shown_edges, &edits.collect::<Vec<_>>());
        entry.shown_version = model.version_id;
        true
    }

    /// formatModified.ts `getModifiedRanges` diffs the model as it is now (`computeDirtyDiff`): the stored changes
    /// when no edit came after them, else a diff of the current text. `None` without a quick diff. With an original
    /// no longer loaded the text cannot be diffed, and the stored changes are from before the edit: no changed lines,
    /// as `getModifiedRanges` answers when `canComputeDirtyDiff` says no.
    pub(in crate::workbench) fn current_quick_diff_line_changes(&self, editor: &OpenEditor) -> Option<Vec<QuickDiffChange>> {
        let entry = self.quick_diff_entry(editor).filter(|entry| !entry.quick_diffs.is_empty())?;
        if entry.changes_version == editor.text_model().version_id {
            return Some(entry.changes.clone());
        }
        let key = (editor.document().scheme.clone(), editor.document().path.clone());
        Some(self.compute_quick_diff_of(&key).map_or_else(Vec::new, |(changes, _)| changes))
    }

    /// quickDiffService.ts `getQuickDiffs`: each provider in order, a contributed one only when its selector scores
    /// the file, answers with an original; each original's content loads as a model (textModelResolverService).
    fn request_original_resources(&mut self, key: (String, PathBuf), generation: u64, cx: &mut Context<Self>) {
        let uri = crate::editor::uri_value(&key.0, &key.1);
        let language = self.editors.model(&key.0, &key.1).map(|model| model.document().language_id.clone()).unwrap_or_default();
        let mut answers = Vec::new();
        for provider in self.quick_diff_providers(&key.0, &key.1) {
            let answer = match &provider.source {
                Source::Scm(handle) if provider.kind == QuickDiffKind::Secondary => self.host.call("ExtHostSCM", "$provideSecondaryOriginalResource", vec![json!(handle), uri.clone(), Value::Null]),
                Source::Scm(handle) => self.host.call("ExtHostSCM", "$provideOriginalResource", vec![json!(handle), uri.clone(), Value::Null]),
                Source::Contributed(handle, selector) => {
                    if crate::language_features::score(selector, &uri, &language, true) == 0 {
                        continue;
                    }
                    self.host.call("ExtHostQuickDiff", "$provideOriginalResource", vec![json!(handle), uri.clone(), Value::Null])
                }
            };
            answers.push((provider, answer));
        }
        cx.spawn(async move |workbench, cx| {
            let mut quick_diffs = Vec::new();
            for (provider, answer) in answers {
                // `Promise.allSettled`: a provider that fails or names nothing is left out.
                let Some(original) = answer.await.ok().and_then(Result::ok).filter(|uri| !uri.is_null()) else { continue };
                let Ok(existing) = workbench.update(cx, |workbench, _| {
                    uri_parts(&original).ok().map(|(scheme, path)| {
                        let side = Side { scheme: scheme.to_string(), path };
                        let loaded = workbench.editors.model(&side.scheme, &side.path).is_some();
                        (side, loaded)
                    })
                }) else {
                    return;
                };
                let Some((side, loaded)) = existing else { continue };
                if !loaded {
                    let Ok(content) = workbench.update(cx, |workbench, _| workbench.host.call("workbench", "resolveTextContent", vec![original.clone()])) else { return };
                    let Some(content) = content.await.ok().and_then(Result::ok) else { continue };
                    let Ok(opened) = workbench.update(cx, |workbench, cx| {
                        workbench.editors.model(&side.scheme, &side.path).is_some() || workbench.try_open_document(&original, &Value::Null, &content, false, cx).is_ok()
                    }) else {
                        return;
                    };
                    if !opened {
                        continue;
                    }
                }
                quick_diffs.push(QuickDiff { id: provider.id, label: provider.label, kind: provider.kind, original: side });
            }
            let _ = workbench.update(cx, |workbench, cx| {
                if let Some(entry) = workbench.quick_diffs.entries.get_mut(&key) {
                    *entry = Entry { quick_diffs, generation: Some(generation), ..Entry::default() };
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// mainThreadQuickDiff.ts `sendSourceControlDiffInformation`: the primary quick diff's changes as
    /// `[originalStart, originalEndExclusive, modifiedStart, modifiedEndExclusive]`, sent when they change.
    fn send_diff_information(&mut self) {
        let handles: Vec<u64> = self.quick_diffs.diff_information.keys().copied().collect();
        for handle in handles {
            let (key, sent) = &self.quick_diffs.diff_information[&handle];
            let entry = self.quick_diffs.entries.get(key);
            let primary = entry.and_then(|entry| entry.quick_diffs.iter().position(|quick_diff| quick_diff.kind == QuickDiffKind::Primary).map(|index| (entry, index)));
            let information = primary.map(|(entry, index)| {
                let changes: Vec<Value> = entry.all_changes.iter().filter(|change| change.provider == index).map(api_change).collect();
                let original = &entry.quick_diffs[index].original;
                json!({ "documentVersion": entry.changes_version, "original": crate::editor::uri_value(&original.scheme, &original.path), "modified": crate::editor::uri_value(&key.0, &key.1), "changes": changes })
            });
            if sent.as_ref() == Some(&information.clone().unwrap_or(Value::Null)) {
                continue;
            }
            self.host.send("ExtHostQuickDiff", "$acceptSourceControlDiffInformation", vec![json!(handle), information.clone().unwrap_or(Value::Null)]);
            self.quick_diffs.diff_information.get_mut(&handle).expect("listed above").1 = Some(information.unwrap_or(Value::Null));
        }
    }

    fn hidden_quick_diff_providers(&mut self) -> &mut HashSet<String> {
        let storage = self.profile_storage.clone();
        self.quick_diffs.hidden.get_or_insert_with(|| storage.lock().unwrap().get(HIDDEN_PROVIDERS_KEY).and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_default())
    }

    /// quickDiffService.ts `isQuickDiffProviderVisible`.
    pub(super) fn quick_diff_provider_visible(&self, id: &str) -> bool {
        match &self.quick_diffs.hidden {
            Some(hidden) => !hidden.contains(id),
            None => self.profile_storage.lock().unwrap().get(HIDDEN_PROVIDERS_KEY).and_then(|raw| serde_json::from_str::<HashSet<String>>(raw).ok()).is_none_or(|hidden| !hidden.contains(id)),
        }
    }

    /// quickDiffService.ts `toggleQuickDiffProviderVisibility` with `saveState`.
    fn toggle_quick_diff_provider_visibility(&mut self, id: &str) {
        let hidden = self.hidden_quick_diff_providers();
        if !hidden.remove(id) {
            hidden.insert(id.to_string());
        }
        let raw = (!hidden.is_empty()).then(|| serde_json::to_string(&hidden.iter().collect::<Vec<_>>()).expect("strings serialize"));
        let mut storage = self.profile_storage.lock().unwrap();
        match raw {
            Some(raw) => storage.set(HIDDEN_PROVIDERS_KEY, raw),
            None => storage.delete(HIDDEN_PROVIDERS_KEY),
        }
    }

    /// The quick diff model of an editor's file; quickDiffDecorator.ts decorates no diff editor.
    pub(super) fn quick_diff_entry(&self, editor: &OpenEditor) -> Option<&Entry> {
        if self.diff_of_side(editor).is_some() {
            return None;
        }
        self.quick_diffs.entries.get(&(editor.document().scheme.clone(), editor.document().path.clone()))
    }

    /// The model's `changes`, empty without a quick diff.
    pub(super) fn quick_diff_changes(&self, editor: &OpenEditor) -> &[QuickDiffChange] {
        self.quick_diff_entry(editor).map_or(&[], |entry| entry.changes.as_slice())
    }

    /// quickDiffDecorator.ts `onDidChange`: the changes of visible quick diffs, without the non-primary ones touching
    /// a primary change, each with whether it is drawn as primary (`primary` or `contributed`).
    fn quick_diff_decorations(&self, editor: &OpenEditor) -> Vec<(QuickDiffChange, bool)> {
        // quickDiffDecorator.ts `QuickDiffWorkbenchController` decorates `visibleTextEditorControls`, which holds no peek's embedded editor.
        if self.editors.peek_editors.iter().any(|peek| peek.editor.model_id == editor.model_id) {
            return Vec::new();
        }
        let Some(entry) = self.quick_diff_entry(editor) else { return Vec::new() };
        let primary = entry.quick_diffs.iter().position(|quick_diff| quick_diff.kind == QuickDiffKind::Primary);
        let mut decorations = Vec::new();
        for change in &entry.shown {
            let quick_diff = &entry.quick_diffs[change.provider];
            if !self.quick_diff_provider_visible(&quick_diff.id) {
                continue;
            }
            let overlaps_primary = entry.shown.iter().any(|other| Some(other.provider) == primary && touches(other.modified, change.modified));
            if quick_diff.kind != QuickDiffKind::Primary && overlaps_primary {
                continue;
            }
            decorations.push((*change, quick_diff.kind != QuickDiffKind::Secondary));
        }
        decorations
    }

    /// dirtydiffDecorator.css: the `dirty-diff-glyph`s of line `index`, 5px into the line decorations lane: a bar
    /// `scm.diffDecorationsGutterWidth` wide (striped per `scm.diffDecorationsGutterPattern`) for added and modified
    /// lines, a 4px triangle on the line's bottom edge for deleted ones, in the secondary colors for a secondary quick
    /// diff. With `scm.diffDecorationsGutterAction` `diff` a glyph is a pointer that opens the change's peek, and on
    /// hover its `:before` grows 6px to the left.
    pub(super) fn quick_diff_glyph(&self, editor: &OpenEditor, index: usize, metrics: EditorMetrics, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        let setting = self.setting("scm.diffDecorations");
        if !matches!(setting.as_str(), Some("all" | "gutter") | None) {
            return None;
        }
        let line = index + 1;
        let decorations: Vec<(QuickDiffChange, bool)> = self
            .quick_diff_decorations(editor)
            .into_iter()
            .filter(|(change, _)| match change.kind {
                ChangeKind::Delete => change.start.max(1) == line,
                _ => (change.start..=change.end).contains(&line),
            })
            .collect();
        if decorations.is_empty() {
            return None;
        }
        let left = metrics.glyph_margin_width() + metrics.line_numbers_width + 5.;
        // dirtydiffDecorator.css: `.margin:hover` shows the glyphs with the fold controls' 0.5s opacity fade.
        let opacity = if self.setting("scm.diffDecorationsGutterVisibility") == json!("hover") { self.fold_controls.opacity(std::time::Instant::now()) } else { 1. };
        let action = self.setting("scm.diffDecorationsGutterAction") != json!("none");
        let key = (editor.model_id, index);
        // quickDiffWidget.ts: the hovered glyph's `:before` grows from 0 to 6px wide, `left` from -2px to -6px, 80ms linear.
        let hover = toggle(&self.quick_diffs.glyph_widths, key, action && self.quick_diffs.hovered_glyph == Some(key), std::time::Duration::from_millis(80), |x| x, !self.is_motion_reduced());
        let width = self.setting("scm.diffDecorationsGutterWidth").as_f64().filter(|width| *width > 0. && *width <= 5.).unwrap_or(3.) as f32;
        let pattern = self.setting("scm.diffDecorationsGutterPattern");
        let gutter_background = self.color("editorGutter.background");
        let mut lane = div().absolute().top_0().left(px(left)).h(px(metrics.line_height)).w(px(width)).opacity(opacity);
        let mut tooltip = std::borrow::Cow::Borrowed("");
        for (change, primary) in decorations {
            let glyph = match change.kind {
                ChangeKind::Delete => {
                    tooltip = crate::nls::localize_key(Some("vs/workbench/contrib/scm/browser/quickDiffDecorator#diffDeleted"), "Removed lines");
                    let color = self.color(if primary { "editorGutter.deletedBackground" } else { "editorGutter.deletedSecondaryBackground" });
                    div().absolute().left_0().top(px(deleted_glyph_top(&change, metrics.line_height))).child(deleted_triangle(color))
                }
                kind => {
                    let added = kind == ChangeKind::Add;
                    tooltip = if added { crate::nls::localize_key(Some("vs/workbench/contrib/scm/browser/quickDiffDecorator#diffAdded"), "Added lines") } else { crate::nls::localize_key(Some("vs/workbench/contrib/scm/browser/quickDiffDecorator#diffModified"), "Changed lines") };
                    let key = match (added, primary) {
                        (true, true) => "editorGutter.addedBackground",
                        (true, false) => "editorGutter.addedSecondaryBackground",
                        (false, true) => "editorGutter.modifiedBackground",
                        (false, false) => "editorGutter.modifiedSecondaryBackground",
                    };
                    let color = self.color(key);
                    let striped = pattern[if added { "added" } else { "modified" }] == true;
                    let bar = |bar: Div| match striped {
                        true => bar.child(stripes(color, gutter_background, width, primary)),
                        false => bar.bg(color),
                    };
                    // `.pattern:before` sits 3px right of where a solid glyph's does.
                    let hover_left = if striped { -3. } else { -6. };
                    let hover_bar = hover.map(|(grown, _)| bar(div().absolute().top_0().h_full().left(px(hover_left + 4. * (1. - grown))).w(px(6. * grown)).overflow_hidden()));
                    bar(div().absolute().inset_0().overflow_hidden()).children(hover_bar)
                }
            };
            lane = lane.child(glyph);
        }
        let lane = lane.id(("quick-diff-glyph", index)).when(hover.is_some_and(|(_, moving)| moving), |lane| lane.child(next_frame())).child(self.hover_target(gpui::SharedString::from(format!("quick-diff-glyph-hover-{index}")), crate::workbench::hover::HoverContent::Text(tooltip.into()), crate::workbench::hover::HoverOptions::mouse()));
        if !action {
            return Some(lane);
        }
        let hover_listener = cx.listener(move |workbench, hovered: &bool, _, cx| {
            match *hovered {
                true => workbench.quick_diffs.hovered_glyph = Some(key),
                false if workbench.quick_diffs.hovered_glyph == Some(key) => workbench.quick_diffs.hovered_glyph = None,
                false => return,
            }
            cx.notify();
        });
        Some(lane.cursor_pointer().on_hover(hover_listener).on_click(cx.listener(move |workbench, _: &gpui::ClickEvent, window, cx| {
            cx.stop_propagation();
            workbench.quick_diff_glyph_clicked(line, window, cx);
        })))
    }

    /// quickDiffDecorator.ts `overviewRuler` lanes (`OverviewRulerLane.Left`): 0-based inclusive line spans and colors.
    pub(super) fn quick_diff_ruler_lines(&self, editor: &OpenEditor) -> Vec<(usize, usize, Option<Rgba>)> {
        if !matches!(self.setting("scm.diffDecorations").as_str(), Some("all" | "overview") | None) {
            return Vec::new();
        }
        let color = |key: &str| self.theme.color(key);
        self.quick_diff_decorations(editor)
            .into_iter()
            .map(|(change, _)| match change.kind {
                ChangeKind::Delete => (change.start.max(1) - 1, change.start.max(1) - 1, color("editorOverviewRuler.deletedForeground")),
                ChangeKind::Add => (change.start - 1, change.end - 1, color("editorOverviewRuler.addedForeground")),
                ChangeKind::Modify => (change.start - 1, change.end - 1, color("editorOverviewRuler.modifiedForeground")),
            })
            .collect()
    }

    /// quickDiffDecorator.ts `minimap` decorations (`MinimapPosition.Gutter`): 0-based inclusive line spans and colors.
    pub(in crate::workbench) fn quick_diff_minimap_lines(&self, editor: &OpenEditor) -> Vec<(usize, usize, Rgba)> {
        if !matches!(self.setting("scm.diffDecorations").as_str(), Some("all" | "minimap") | None) {
            return Vec::new();
        }
        let mut lines = Vec::new();
        for (change, _) in self.quick_diff_decorations(editor) {
            let (start, end, key) = match change.kind {
                ChangeKind::Delete => (change.start.max(1), change.start.max(1), "minimapGutter.deletedBackground"),
                ChangeKind::Add => (change.start, change.end, "minimapGutter.addedBackground"),
                ChangeKind::Modify => (change.start, change.end, "minimapGutter.modifiedBackground"),
            };
            if let Some(color) = self.theme.color(key) {
                lines.push((start - 1, end - 1, color));
            }
        }
        lines
    }
}

/// quickDiffDecorator.ts `Number.MAX_VALUE`: the end of any line, with room left to move by a column count.
const LINE_END: usize = usize::MAX / 2;

/// A change's decoration range (quickDiffDecorator.ts): from column 1 of its first line to column 1 of its last, a
/// deletion's on the end of the line above it, as 0-based positions. A deletion at the start of the file keeps line 0.
fn mark_edges(change: &QuickDiffChange) -> (crate::editor::Position, crate::editor::Position) {
    use crate::editor::Position;
    match (change.start, change.end) {
        (0, _) => (Position::new(0, 0), Position::new(0, 0)),
        (start, 0) => (Position::new(start - 1, LINE_END), Position::new(start - 1, LINE_END)),
        (start, end) => (Position::new(start - 1, 0), Position::new(end - 1, 0)),
    }
}

/// The changes follow `edits`, the replaces the model made after their version (`TextModel::edits_since`), as their
/// decorations do until the next diff: each edge of their range (`edges`, from `mark_edges`) moves as
/// `folding.rs::tracked` moves a marker (intervalTree.ts `nodeAcceptEdit`), the start sticking to the char before it
/// and the end not, so the range grows when text is typed at its edges (`AlwaysGrowsWhenTypingAtEdges`).
fn follow_edits(changes: &mut [QuickDiffChange], edges: &mut [(crate::editor::Position, crate::editor::Position)], edits: &[(crate::editor::Position, crate::editor::Position, crate::editor::Position)]) {
    use crate::editor::folding::tracked;
    for (change, (start, end)) in changes.iter_mut().zip(edges.iter_mut()) {
        // Line 0 is the place before the first line, where a deletion at the start of the file shows.
        if change.start == 0 {
            continue;
        }
        for &(edit_start, edit_end, new_end) in edits {
            *start = tracked(*start, edit_start, edit_end, new_end, true);
            *end = tracked(*end, edit_start, edit_end, new_end, false).max(*start);
        }
        change.start = start.line + 1;
        if change.end == 0 {
            change.modified = diff::LineRange { start: change.start + 1, end: change.start + 1 };
        } else {
            change.end = end.line + 1;
            change.modified = diff::LineRange { start: change.start, end: change.end + 1 };
        }
    }
}

/// `.dirty-diff-deleted:after` sits on the line's bottom edge; `.top`, for lines deleted at the start of the file,
/// on the top edge of line 1.
fn deleted_glyph_top(change: &QuickDiffChange, line_height: f32) -> f32 {
    if change.start == 0 { -4. } else { line_height - 4. }
}

/// `.dirty-diff-deleted:after`: 4px transparent top and bottom borders around a 4px left border, drawn as the
/// right-pointing triangle they make, one 1px column per step.
fn deleted_triangle(color: Rgba) -> Div {
    div().flex().items_center().h(px(8.)).children((0..4).map(move |column| div().w(px(1.)).h(px(8. - 2. * column as f32)).bg(color)))
}

/// `.dirty-diff-*.pattern`: a `width` square tile of a 45 degree `linear-gradient` (-45deg for a primary quick diff),
/// the color on its first and third quarters and the gutter background between, repeated down the line.
pub(in crate::workbench) fn stripes(color: Rgba, background: Rgba, width: f32, primary: bool) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let rows = (f32::from(bounds.size.height)).ceil() as usize;
            for y in 0..rows {
                for x in 0..width.ceil() as usize {
                    let (tile_x, tile_y) = (x as f32 + 0.5, (y as f32 + 0.5) % width);
                    let position = if primary { 1. - (tile_x + tile_y) / (2. * width) } else { 0.5 + (tile_x - tile_y) / (2. * width) };
                    let quarter = (position.clamp(0., 0.999) * 4.) as usize;
                    let color_at = if quarter % 2 == 0 { color } else { background };
                    let origin = bounds.origin + point(px(x as f32), px(y as f32));
                    window.paint_quad(fill(Bounds::new(origin, size(px(1.), px(1.))), color_at));
                }
            }
        },
    )
    .absolute()
    .inset_0()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    fn change(kind: ChangeKind, (start, end): (usize, usize), (original_start, original_end): (usize, usize), provider: usize, modified: (usize, usize)) -> QuickDiffChange {
        QuickDiffChange { kind, start, end, original_start, original_end, provider, modified: diff::LineRange { start: modified.0, end: modified.1 } }
    }

    #[test]
    fn quick_diff_counts_complete_lines_inserted_into_an_empty_file_as_added() {
        let (changes, _) = compute_changes(&[(QuickDiffKind::Primary, &lines(""))], &lines("added\n"), quick_diff_options(true));
        assert_eq!(changes, [change(ChangeKind::Add, (1, 1), (0, 0), 0, (1, 2))]);
    }

    #[test]
    fn line_changes_follow_to_line_changes() {
        let changes = line_changes(&diff::compute_diff(&lines("a\nb\nc\nd\ne"), &lines("a\nB\nc\nnew\nd"), quick_diff_options(false)), 0);
        assert_eq!(
            changes,
            vec![
                change(ChangeKind::Modify, (2, 2), (2, 2), 0, (2, 3)),
                change(ChangeKind::Add, (4, 4), (3, 0), 0, (4, 5)),
                change(ChangeKind::Delete, (5, 0), (5, 5), 0, (6, 6)),
            ]
        );
    }

    /// quickDiffDecorator.ts (#349832): lines deleted at the start of the file show at the top of line 1.
    #[test]
    fn a_deleted_first_line_shows_at_the_top_of_line_one() {
        let changes = line_changes(&diff::compute_diff(&lines("x\na\nb\nc"), &lines("a\nb"), quick_diff_options(false)), 0);
        let tops: Vec<f32> = changes.iter().map(|change| deleted_glyph_top(change, 20.)).collect();
        assert_eq!(tops, [-4., 16.]);
    }

    #[test]
    fn quick_diff_secondary_changes_that_repeat_the_primary_stay_out_of_changes() {
        // HEAD has `b`, the index stages `B` on line 2; the working tree also edits line 4.
        let (head, index, modified) = (lines("a\nb\nc\nd"), lines("a\nB\nc\nd"), lines("a\nB\nc\nD"));
        let (changes, all) = compute_changes(&[(QuickDiffKind::Primary, &index), (QuickDiffKind::Secondary, &head)], &modified, quick_diff_options(false));
        // The index diff has line 4; the HEAD diff has lines 2 and 4, and its line 4 repeats the primary's.
        assert_eq!(changes.iter().map(|change| (change.start, change.provider)).collect::<Vec<_>>(), [(2, 1), (4, 0)]);
        assert_eq!(all.iter().map(|change| (change.start, change.provider)).collect::<Vec<_>>(), [(2, 1), (4, 0), (4, 1)]);
    }

    #[gpui::test]
    fn quick_diff_contributed_providers_and_diff_information_follow_main_thread_quick_diff(cx: &mut gpui::TestAppContext) {
        let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let dir = std::env::temp_dir().join(format!("code-gpui-quick-diff-api-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = if cfg!(windows) { dir.join("a.md") } else { dir.canonicalize().unwrap().join("a.md") };
        std::fs::write(&file, "one\nTWO").unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), settings, crate::host_sync::HostSync::new(sender), cx));
        let uri = exthost::scan::file_uri(&file);
        let original = json!({ "scheme": "ext", "path": file.to_string_lossy() });
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.open_file(file.clone(), true, window, cx);
            drop(workbench.handle_quick_diff_request("$registerQuickDiffProvider", &[json!(7), json!([{ "pattern": "**/*.md" }]), json!("ext.diff"), json!("Ext"), Value::Null], cx));
            drop(workbench.handle_quick_diff_request("$registerQuickDiffProvider", &[json!(8), json!([{ "pattern": "**/*.ts" }]), json!("ext.ts"), json!("TS"), Value::Null], cx));
            drop(workbench.handle_quick_diff_request("$createSourceControlDiffInformation", &[json!(3), uri.clone()], cx));
            // `includeChatEdits` (1.150.0) adds chat edits, which the port removed: the quick diff's information alone.
            drop(workbench.handle_quick_diff_request("$createSourceControlDiffInformation", &[json!(4), uri.clone(), json!(true)], cx));
            workbench.update_quick_diff(cx);
        });
        // Only the provider whose selector scores the file is asked.
        let mut sent: Vec<Value> = Vec::new();
        let mut asked: Vec<HostMessageArgs> = Vec::new();
        let mut editor_sent: Vec<Value> = Vec::new();
        for message in receiver.try_iter() {
            match message.method {
                "$provideOriginalResource" => asked.push((message.proxy, message.args, message.reply)),
                "$acceptSourceControlDiffInformation" => sent.push(json!(message.args)),
                "$acceptEditorDiffInformation" => editor_sent.push(json!(message.args)),
                _ => {}
            }
        }
        assert_eq!(asked.iter().map(|(proxy, args, _)| (*proxy, args[0].clone())).collect::<Vec<_>>(), [("ExtHostQuickDiff", json!(7))]);
        for (_, _, reply) in asked {
            reply.unwrap().send(Ok(original.clone())).unwrap();
        }
        cx.run_until_parked();
        let resolve: Vec<_> = receiver.try_iter().filter(|message| message.method == "resolveTextContent").collect();
        for message in resolve {
            message.reply.unwrap().send(Ok(json!("one\ntwo"))).unwrap();
        }
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, _, cx| workbench.update_quick_diff(cx));
        for message in receiver.try_iter() {
            match message.method {
                "$acceptSourceControlDiffInformation" => sent.push(json!(message.args)),
                "$acceptEditorDiffInformation" => editor_sent.push(json!(message.args)),
                _ => {}
            }
        }
        // A contributed quick diff is not the primary one, so the information is undefined.
        sent.sort_by_key(|args| args[0].as_u64());
        assert_eq!(sent, [json!([3, null]), json!([4, null])]);
        // The text editor hears of every quick diff of its file: none before the originals load, then the contributed one.
        let id = workbench.read_with(cx, |workbench, _| crate::host_sync::snapshot_id(workbench.editors.active().unwrap()));
        assert_eq!(editor_sent.first(), Some(&json!([id, []])));
        let last = &editor_sent.last().unwrap()[1][0];
        assert_eq!((&last["original"]["scheme"], &last["modified"]["scheme"], &last["changes"]), (&json!("ext"), &json!("file"), &json!([[2, 3, 2, 3]])));
        let line_changes = workbench.read_with(cx, |workbench, _| (workbench.editor_line_changes(&id), workbench.editor_line_changes("unknown").is_err()));
        assert_eq!(line_changes, (Ok(json!([])), true));
        let changes = workbench.read_with(cx, |workbench, _| workbench.quick_diff_changes(workbench.editors.active().unwrap()).iter().map(|change| (change.start, change.provider)).collect::<Vec<_>>());
        assert_eq!(changes, [(2, 0)]);
    }

    type HostMessageArgs = (&'static str, Vec<Value>, Option<futures::channel::oneshot::Sender<Result<Value, Value>>>);

    fn position(line: usize) -> crate::editor::Position {
        crate::editor::Position::new(line, 0)
    }

    #[test]
    fn changes_follow_the_edits_made_after_their_diff() {
        // Line 5 modified, lines 7 to 8 added, lines deleted after line 10.
        let diffed = [change(ChangeKind::Modify, (5, 5), (5, 5), 0, (5, 6)), change(ChangeKind::Add, (7, 8), (6, 0), 0, (7, 9)), change(ChangeKind::Delete, (10, 0), (9, 10), 0, (11, 11))];
        let starts = |changes: &[QuickDiffChange]| changes.iter().map(|change| (change.start, change.end)).collect::<Vec<_>>();
        // Version 3 types two line breaks on line 2; version 4 removes lines 9 and 10, from the end of line 8.
        let edits = [(position(1), position(1), position(3)), (position(7), position(9), position(7))];
        let mut changes = diffed;
        follow_edits(&mut changes, &mut diffed.iter().map(mark_edges).collect::<Vec<_>>(), &edits);
        assert_eq!(starts(&changes), [(7, 7), (8, 8), (10, 0)]);
        assert_eq!((changes[0].modified.start, changes[0].modified.end), (7, 8));
        let mut changes = diffed;
        follow_edits(&mut changes, &mut diffed.iter().map(mark_edges).collect::<Vec<_>>(), &edits[1..]);
        assert_eq!(starts(&changes), [(5, 5), (7, 8), (8, 0)]);
    }

    /// The decorations of the active editor's quick diff, the changes the diff found, and the version they are for.
    fn quick_diff_state(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> (u32, Vec<(ChangeKind, usize)>, Vec<(ChangeKind, usize)>) {
        workbench.update_in(cx, |workbench, _, cx| {
            workbench.update_quick_diff(cx);
            let editor = workbench.editors.active().unwrap();
            let lines = |changes: &mut dyn Iterator<Item = QuickDiffChange>| changes.map(|change| (change.kind, change.start)).collect::<Vec<_>>();
            let shown = lines(&mut workbench.quick_diff_decorations(editor).into_iter().map(|(change, _)| change));
            let changes = lines(&mut workbench.quick_diff_changes(editor).iter().copied());
            (workbench.quick_diff_entry(editor).unwrap().changes_version, shown, changes)
        })
    }

    /// quickDiffModel.ts `_diffDelayer`: typing moves the decorations at once and diffs 200 ms after the last edit;
    /// the changes the peek and the API read stay as the last diff found them until then.
    #[gpui::test]
    fn an_edit_diffs_the_model_again_after_the_typing_stops(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "delay", "one\nTWO", &[("HEAD", "one\ntwo", QuickDiffKind::Primary, "git")]);
        let (diffed, shown, changes) = quick_diff_state(&workbench, cx);
        assert_eq!((shown, changes), (vec![(ChangeKind::Modify, 2)], vec![(ChangeKind::Modify, 2)]));
        let typed = |workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("type", vec![json!({ "text": "zero\n" })], window, cx)));
        };
        // A new first line: the decoration moves down with it, and no diff runs yet.
        typed(&workbench, cx);
        assert_eq!(quick_diff_state(&workbench, cx), (diffed, vec![(ChangeKind::Modify, 3)], vec![(ChangeKind::Modify, 2)]));
        // Another edit before the delay ends starts the wait again.
        cx.executor().advance_clock(DIFF_DELAY - Duration::from_millis(50));
        typed(&workbench, cx);
        assert_eq!(quick_diff_state(&workbench, cx), (diffed, vec![(ChangeKind::Modify, 4)], vec![(ChangeKind::Modify, 2)]));
        cx.executor().advance_clock(DIFF_DELAY - Duration::from_millis(50));
        cx.run_until_parked();
        assert_eq!(quick_diff_state(&workbench, cx).0, diffed);
        // `DIFF_DELAY` after the last edit, the model is diffed: the two typed lines are added lines.
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        let (version, shown, changes) = quick_diff_state(&workbench, cx);
        assert!(version > diffed);
        assert_eq!(shown, [(ChangeKind::Add, 1), (ChangeKind::Modify, 4)]);
        assert_eq!(changes, shown);
    }

    /// An edit of more replaces than the model logs (one Replace All) cannot be replayed: the model is diffed at
    /// once rather than drawing its changes a line off. Only the last line differs from the original before it.
    #[gpui::test]
    fn an_edit_the_log_cannot_replay_diffs_at_once(cx: &mut gpui::TestAppContext) {
        let text = format!("{}CHANGED", "x\na\n".repeat(1001));
        let original = format!("{}line", "x\na\n".repeat(1001));
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "replace-all", &text, &[("HEAD", &original, QuickDiffKind::Primary, "git")]);
        let modified = |changes: Vec<(ChangeKind, usize)>| changes.into_iter().filter(|(kind, _)| *kind == ChangeKind::Modify).collect::<Vec<_>>();
        let (diffed, shown, _) = quick_diff_state(&workbench, cx);
        assert_eq!(shown, [(ChangeKind::Modify, 2003)]);
        // Each `x` line goes, in one edit: 1001 replaces at one version.
        workbench.update_in(cx, |workbench, _, cx| {
            let editor = workbench.editors.active_mut().unwrap();
            let edits = (0..1001).map(|index| (crate::editor::Position::new(2 * index, 0), crate::editor::Position::new(2 * index + 1, 0), String::new(), false)).collect();
            let change = editor.execute_edits(edits, None, crate::editor::EditReason::ApplyEdits);
            workbench.editor_content_changed(change, crate::workbench::model_events::Cursor::model_change(), cx);
        });
        let (version, shown, changes) = quick_diff_state(&workbench, cx);
        // The original still has the `x` lines, which now show as deleted; the changed last line is line 1002.
        assert_eq!((modified(shown), modified(changes)), (vec![(ChangeKind::Modify, 1002)], vec![(ChangeKind::Modify, 1002)]));
        assert!(version > diffed);
    }

    /// Applies one edit to the active editor and runs the model listeners, as typing does.
    fn edit(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, start: (usize, usize), end: (usize, usize), text: &str) {
        workbench.update_in(cx, |workbench, _, cx| {
            let editor = workbench.editors.active_mut().unwrap();
            let edits = vec![(crate::editor::Position::new(start.0, start.1), crate::editor::Position::new(end.0, end.1), text.to_string(), false)];
            let change = editor.execute_edits(edits, None, crate::editor::EditReason::ApplyEdits);
            workbench.editor_content_changed(change, crate::workbench::model_events::Cursor::model_change(), cx);
        });
    }

    /// A decoration's range starts and ends on column 1 of its lines (quickDiffDecorator.ts) and grows when text is
    /// typed at its edges (`AlwaysGrowsWhenTypingAtEdges`): a line typed at the start of a marked line falls inside
    /// the mark, which now ends on the line it marked.
    #[gpui::test]
    fn a_line_typed_at_the_start_of_a_marked_line_moves_the_mark_end_with_it(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "column-zero", "a\nB\nc\nd\nE", &[("HEAD", "a\nb\nc\nd\ne", QuickDiffKind::Primary, "git")]);
        let marks = |workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext| {
            quick_diff_state(workbench, cx);
            workbench.read_with(cx, |workbench, _| workbench.quick_diff_decorations(workbench.editors.active().unwrap()).into_iter().map(|(change, _)| (change.start, change.end)).collect::<Vec<_>>())
        };
        assert_eq!(marks(&workbench, cx), [(2, 2), (5, 5)]);
        // `x` and a line break at the start of line 2: `B` is now line 3, and line 5's `E` line 6.
        edit(&workbench, cx, (1, 0), (1, 0), "x\n");
        assert_eq!(marks(&workbench, cx), [(2, 3), (6, 6)]);
        // A line break at the end of line 3 leaves the mark where it is.
        edit(&workbench, cx, (2, 1), (2, 1), "\n");
        assert_eq!(marks(&workbench, cx), [(2, 3), (7, 7)]);
        // One char at a time moves the mark as one edit of the same text: the edges keep their columns between edits.
        // `y` at the start of the mark's last line moves its end past the `y`; a line break after the `y` then leaves
        // `B` on line 4, inside the mark.
        edit(&workbench, cx, (2, 0), (2, 0), "y");
        assert_eq!(marks(&workbench, cx), [(2, 3), (7, 7)]);
        edit(&workbench, cx, (2, 1), (2, 1), "\n");
        assert_eq!(marks(&workbench, cx), [(2, 4), (8, 8)]);
    }

    /// Going to a change while an edit waits for its diff goes to the change of the text as it is: lines removed
    /// above the changed line move the change up, though the diff has not run.
    #[gpui::test]
    fn going_to_a_change_after_removing_lines_diffs_the_model_first(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "go-to-change", "one\ntwo\nTHREE\nfour", &[("HEAD", "one\ntwo\nthree\nfour", QuickDiffKind::Primary, "git")]);
        assert_eq!(quick_diff_state(&workbench, cx).1, [(ChangeKind::Modify, 3)]);
        edit(&workbench, cx, (0, 0), (2, 0), "");
        quick_diff_state(&workbench, cx);
        for (command, line) in [("workbench.action.editor.nextChange", 0), ("editor.action.dirtydiff.next", 0)] {
            workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(command, vec![], window, cx)));
            let selection = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().selection().head.line);
            assert_eq!(selection, line, "{command}");
        }
    }

    fn peek_state(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> (Option<usize>, usize) {
        workbench.read_with(cx, |workbench, _| (workbench.quick_diffs.widget.as_ref().map(|widget| widget.index), workbench.editors.active().unwrap().selection().head.line))
    }

    fn run(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, command: &str) {
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(command, vec![], window, cx)));
        quick_diff_state(workbench, cx);
    }

    /// The peek's next change finds a change an edit made while the peek showed the only one, before the diff runs.
    #[gpui::test]
    fn the_peek_goes_to_a_change_made_while_it_showed_the_only_one(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "peek-new-change", "one\nTWO\nthree\nfour", &[("HEAD", "one\ntwo\nthree\nfour", QuickDiffKind::Primary, "git")]);
        quick_diff_state(&workbench, cx);
        run(&workbench, cx, "editor.action.dirtydiff.next");
        assert_eq!(peek_state(&workbench, cx), (Some(0), 1));
        edit(&workbench, cx, (3, 0), (3, 4), "FOUR");
        run(&workbench, cx, "editor.action.dirtydiff.next");
        assert_eq!(peek_state(&workbench, cx), (Some(1), 3));
    }

    /// The diff a next change runs first keeps the peek on the change it showed, so the step goes to the change
    /// after it and not the one after that.
    #[gpui::test]
    fn the_peek_steps_from_the_change_it_showed_when_the_diff_runs_first(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "peek-step", "A\nb\nC\nd\nE", &[("HEAD", "a\nb\nc\nd\ne", QuickDiffKind::Primary, "git")]);
        quick_diff_state(&workbench, cx);
        run(&workbench, cx, "editor.action.dirtydiff.next");
        assert_eq!(peek_state(&workbench, cx), (Some(0), 0));
        // A line added to the first change: `C` is now line 4.
        edit(&workbench, cx, (0, 1), (0, 1), "\nX");
        run(&workbench, cx, "editor.action.dirtydiff.next");
        assert_eq!(peek_state(&workbench, cx), (Some(1), 3));
    }

    /// A peek action sends the changes of the text as it is: lines typed above the shown change while the diff
    /// waits move it in the arguments too. A change the diff no longer finds as it was shown runs nothing.
    #[gpui::test]
    fn a_peek_action_sends_the_changes_of_the_text_as_it_is(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "peek-action", "one\nTWO\nthree\nFOUR", &[("HEAD", "one\ntwo\nthree\nfour", QuickDiffKind::Primary, "git")]);
        let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = sent.clone();
        workbench.update_in(cx, |workbench, _, _| {
            workbench.commands.register("test.quickDiffAction", move |_, args, _, _| {
                record.borrow_mut().push((args[1][args[2].as_u64().unwrap() as usize]["modifiedStartLineNumber"].as_u64().unwrap(), args[1].as_array().unwrap().len()));
                Outcome::done()
            });
        });
        quick_diff_state(&workbench, cx);
        run(&workbench, cx, "editor.action.dirtydiff.next");
        edit(&workbench, cx, (0, 0), (0, 0), "zero\n");
        workbench.update_in(cx, |workbench, window, cx| workbench.run_quick_diff_action("test.quickDiffAction", window, cx));
        assert_eq!(*sent.borrow(), [(3, 3)]);
        // The shown change typed back to the original: the action does not run on the change the peek moves to.
        run(&workbench, cx, "editor.action.dirtydiff.next");
        let shown = peek_state(&workbench, cx).0.unwrap();
        let line = workbench.read_with(cx, |workbench, _| workbench.quick_diff_changes(workbench.editors.active().unwrap())[shown].start - 1);
        let text = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().lines[line].clone());
        edit(&workbench, cx, (line, 0), (line, text.chars().count()), &text.to_lowercase());
        workbench.update_in(cx, |workbench, window, cx| workbench.run_quick_diff_action("test.quickDiffAction", window, cx));
        assert_eq!(sent.borrow().len(), 1);
    }

    /// Opens `name` beside the window's first file, pinned and active, with one primary quick diff against `original`.
    fn open_second_file(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, name: &str, text: &str, original: &str) {
        workbench.update_in(cx, |workbench, window, cx| {
            let dir = workbench.editors.active().unwrap().document().path.parent().unwrap().to_path_buf();
            let file = dir.join(name);
            std::fs::write(&file, text).unwrap();
            workbench.open_file(file.clone(), true, window, cx);
            let uri = json!({ "scheme": "git", "path": file.to_string_lossy(), "query": "{\"ref\":\"HEAD\"}" });
            workbench.try_open_document(&uri, &Value::Null, &json!(original), false, cx).unwrap();
            let (scheme, path) = crate::workbench::host_requests::uri_parts(&uri).map(|(scheme, path)| (scheme.to_string(), path)).unwrap();
            let quick_diffs = vec![QuickDiff { id: "git".into(), label: "Git".into(), kind: QuickDiffKind::Primary, original: Side { scheme, path } }];
            let entry = Entry { quick_diffs, generation: Some(workbench.quick_diffs.generation), ..Default::default() };
            workbench.quick_diffs.entries.insert(("file".into(), file), entry);
        });
        quick_diff_state(workbench, cx);
    }

    /// The diff an edit of one file waits for touches only that file's peek: when it runs after another file's peek
    /// opened, that peek and its editor's cursor stay where they are.
    #[gpui::test]
    fn the_wait_of_one_file_leaves_the_peek_of_another_where_it_is(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "two-files", "ONE\ntwo\nthree", &[("HEAD", "one\ntwo\nthree", QuickDiffKind::Primary, "git")]);
        quick_diff_state(&workbench, cx);
        // An edit of `a.txt` that waits for its diff: a line typed above its change.
        edit(&workbench, cx, (0, 0), (0, 0), "zero\n");
        quick_diff_state(&workbench, cx);
        open_second_file(&workbench, cx, "b.txt", "a\nB\nc\nD", "a\nb\nc\nd");
        run(&workbench, cx, "editor.action.dirtydiff.next");
        let peek = peek_state(&workbench, cx);
        assert_eq!(peek, (Some(0), 1));
        cx.executor().advance_clock(DIFF_DELAY);
        cx.run_until_parked();
        assert_eq!(peek_state(&workbench, cx), peek);
        // `a.txt` has its new diff all the same: its changes are for its text as it is.
        let a_diffed = workbench.read_with(cx, |workbench, _| {
            let (key, entry) = workbench.quick_diffs.entries.iter().find(|(key, _)| key.1.ends_with("a.txt")).unwrap();
            entry.changes_version == workbench.editors.model(&key.0, &key.1).unwrap().text_model().version_id
        });
        assert!(a_diffed);
    }

    /// A peek action runs nothing while the originals are asked for again after an edit: the diff cannot run, and
    /// the changes it would send are from before the edit.
    #[gpui::test]
    fn a_peek_action_waits_while_the_originals_are_asked_for_again(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "peek-pending", "one\nTWO\nthree", &[("HEAD", "one\ntwo\nthree", QuickDiffKind::Primary, "git")]);
        let sent = std::rc::Rc::new(std::cell::Cell::new(0));
        let record = sent.clone();
        workbench.update_in(cx, |workbench, _, _| {
            workbench.commands.register("test.quickDiffAction", move |_, _, _, _| {
                record.set(record.get() + 1);
                Outcome::done()
            });
        });
        quick_diff_state(&workbench, cx);
        run(&workbench, cx, "editor.action.dirtydiff.next");
        edit(&workbench, cx, (0, 0), (0, 0), "zero\n");
        quick_diff_state(&workbench, cx);
        // A source control change: the originals are asked for again, and the entry waits for them.
        workbench.update_in(cx, |workbench, _, _| {
            workbench.quick_diffs.generation += 1;
            workbench.quick_diffs.entries.values_mut().for_each(|entry| entry.pending = true);
        });
        workbench.update_in(cx, |workbench, window, cx| workbench.run_quick_diff_action("test.quickDiffAction", window, cx));
        assert_eq!(sent.get(), 0);
        assert!(workbench.read_with(cx, |workbench, _| workbench.quick_diffs.widget.is_some()));
    }

    /// Format Modified Lines after an edit with an original that is no longer loaded finds no changed lines, as
    /// formatModified.ts does when it cannot diff, and not the lines the last diff found before the edit.
    #[gpui::test]
    fn the_modified_lines_after_an_edit_without_the_original_are_none(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = super::super::quick_diff_widget::tests::quick_diff_window(cx, "format-unloaded", "one\nTWO\nthree", &[("HEAD", "one\ntwo\nthree", QuickDiffKind::Primary, "git")]);
        quick_diff_state(&workbench, cx);
        edit(&workbench, cx, (0, 0), (0, 0), "zero\n");
        quick_diff_state(&workbench, cx);
        let changes = workbench.update_in(cx, |workbench, _, _| {
            workbench.quick_diffs.entries.values_mut().for_each(|entry| entry.quick_diffs[0].original.path = std::path::PathBuf::from("/not-loaded"));
            workbench.current_quick_diff_line_changes(workbench.editors.active().unwrap()).map(|changes| changes.iter().map(|change| change.start).collect::<Vec<_>>())
        });
        assert_eq!(changes, Some(vec![]));
    }

    #[test]
    fn quick_diff_providers_sort_rooted_first_then_by_kind() {
        let provider = |id: &str, root: Option<&str>, kind| Provider { id: id.into(), label: id.into(), root: root.map(PathBuf::from), kind, source: Source::Scm(0) };
        let mut providers = vec![provider("c", None, QuickDiffKind::Contributed), provider("s", Some("/r"), QuickDiffKind::Secondary), provider("p", Some("/r"), QuickDiffKind::Primary)];
        sort_providers(&mut providers);
        assert_eq!(providers.iter().map(|provider| provider.id.as_str()).collect::<Vec<_>>(), ["p", "s", "c"]);
    }

    #[gpui::test]
    fn non_quick_diff_scm_updates_do_not_retrigger_quick_diff_and_loaded_originals_are_reused(cx: &mut gpui::TestAppContext) {
        let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let dir = std::env::temp_dir().join(format!("code-gpui-quick-diff-scm-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = if cfg!(windows) { dir.clone() } else { dir.canonicalize().unwrap() };
        let file = root.join("a.txt");
        std::fs::write(&file, "one\nTWO").unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(
            config::registry::Registry::with_extensions(&[]),
            dir.join("User"),
            None,
        )));
        let (workbench, cx) = cx.add_window_view(|_, cx| {
            Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), settings, crate::host_sync::HostSync::new(sender), cx)
        });
        let original = json!({ "scheme": "svn", "path": file.to_string_lossy() });
        let gen_after_register = workbench.update_in(cx, |workbench, window, cx| {
            workbench.open_file(file.clone(), true, window, cx);
            drop(workbench.handle_scm_request(
                "$registerSourceControl",
                &[json!(1), json!(null), json!("svn"), json!("SVN"), json!({ "scheme": "file", "path": root.to_string_lossy() })],
                window,
                cx,
            ));
            drop(workbench.handle_scm_request("$updateSourceControl", &[json!(1), json!({ "hasQuickDiffProvider": true })], window, cx));
            workbench.update_quick_diff(cx);
            workbench.quick_diffs.generation
        });
        // Complete the initial quick diff fetch.
        for message in receiver.try_iter() {
            if message.method == "$provideOriginalResource" {
                message.reply.unwrap().send(Ok(original.clone())).unwrap();
            }
        }
        cx.run_until_parked();
        let initial_resolves: Vec<_> = receiver.try_iter().filter(|message| message.method == "resolveTextContent").collect();
        assert_eq!(initial_resolves.len(), 1);
        for message in initial_resolves {
            message.reply.unwrap().send(Ok(json!("one\ntwo"))).unwrap();
        }
        cx.run_until_parked();

        // Status bar / count updates must not bump quick_diffs.generation or trigger another quick diff fetch.
        let gen_after_status = workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.handle_scm_request(
                "$updateSourceControl",
                &[json!(1), json!({ "statusBarCommands": [{ "id": "svn.sync", "title": "$(sync~spin)" }], "count": 3 })],
                window,
                cx,
            ));
            workbench.update_quick_diff(cx);
            workbench.quick_diffs.generation
        });
        assert_eq!(gen_after_status, gen_after_register);
        assert!(receiver.try_iter().all(|message| message.method != "$provideOriginalResource" && message.method != "resolveTextContent"));

        // Even when quick diff provider metadata changes, an already-loaded original model is reused without calling resolveTextContent again.
        workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.handle_scm_request("$updateSourceControl", &[json!(1), json!({ "quickDiffLabel": "SVN Base" })], window, cx));
            workbench.update_quick_diff(cx);
        });
        let metadata_queries: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideOriginalResource").collect();
        assert_eq!(metadata_queries.len(), 1);
        for message in metadata_queries {
            message.reply.unwrap().send(Ok(original.clone())).unwrap();
        }
        cx.run_until_parked();
        assert!(receiver.try_iter().all(|message| message.method != "resolveTextContent"));

        // `$spliceResourceStates` must bump generation so a file that previously had no original resource re-queries and picks up its quick diff.
        let untracked = root.join("b.txt");
        std::fs::write(&untracked, "alpha\nBETA").unwrap();
        let untracked_original = json!({ "scheme": "svn", "path": untracked.to_string_lossy() });
        let gen_before_splice = workbench.update_in(cx, |workbench, window, cx| {
            workbench.open_file(untracked.clone(), true, window, cx);
            workbench.update_quick_diff(cx);
            workbench.quick_diffs.generation
        });
        let initial_untracked_queries: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideOriginalResource").collect();
        assert_eq!(initial_untracked_queries.len(), 1);
        for message in initial_untracked_queries {
            message.reply.unwrap().send(Ok(Value::Null)).unwrap();
        }
        cx.run_until_parked();
        let has_changes_before_splice = workbench.update_in(cx, |workbench, _, cx| {
            workbench.update_quick_diff(cx);
            workbench.current_quick_diff_line_changes(workbench.editors.active().unwrap()).is_some()
        });
        assert!(!has_changes_before_splice);

        let gen_after_splice = workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.handle_scm_request(
                "$spliceResourceStates",
                &[json!(1), json!([[0, [[0, 0, []]]]])],
                window,
                cx,
            ));
            workbench.update_quick_diff(cx);
            workbench.quick_diffs.generation
        });
        assert!(gen_after_splice > gen_before_splice);
        let splice_queries: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideOriginalResource").collect();
        assert_eq!(splice_queries.len(), 1);
        for message in splice_queries {
            message.reply.unwrap().send(Ok(untracked_original.clone())).unwrap();
        }
        cx.run_until_parked();
        let splice_resolves: Vec<_> = receiver.try_iter().filter(|message| message.method == "resolveTextContent").collect();
        assert_eq!(splice_resolves.len(), 1);
        for message in splice_resolves {
            message.reply.unwrap().send(Ok(json!("alpha\nbeta"))).unwrap();
        }
        cx.run_until_parked();
        let changes_after_splice = workbench.update_in(cx, |workbench, _, cx| {
            workbench.update_quick_diff(cx);
            workbench.current_quick_diff_line_changes(workbench.editors.active().unwrap()).map(|changes| changes.iter().map(|change| change.start).collect::<Vec<_>>())
        });
        assert_eq!(changes_after_splice, Some(vec![2]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
