//! "Is playback working?" self-test dialog: runs probes concurrently, streams
//! each row as it finishes, and copies a sanitised report for bug reports.

use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::task::AbortHandle;

use super::App;
use crate::{
    SelfTest, SelfTestRow,
    i18n::{self, tr},
    self_test::{self, Outcome, Probe},
};

pub(super) struct SelfTestState {
    generation: Arc<AtomicU64>,
    task: Option<AbortHandle>,
    results: Vec<(Probe, Outcome)>,
    rows: Rc<VecModel<SelfTestRow>>,
}

impl Default for SelfTestState {
    fn default() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            task: None,
            results: Vec::new(),
            rows: Rc::new(VecModel::default()),
        }
    }
}

impl Drop for SelfTestState {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

// Titles and summaries stay English for the copied report, so they're translated here.
fn probe_row(probe: &Probe, outcome: Option<&Outcome>) -> SelfTestRow {
    let title: SharedString = match probe {
        Probe::Client(name) => tr!("Stream client {}", name).into(),
        _ => i18n::text(&probe.title()).into(),
    };
    match outcome {
        None => SelfTestRow {
            title,
            summary: tr!("Testing…").into(),
            detail: SharedString::new(),
            elapsed: SharedString::new(),
            status: 0,
        },
        Some(outcome) => SelfTestRow {
            title,
            summary: i18n::text(&outcome.summary).into(),
            detail: outcome.detail.as_str().into(),
            elapsed: tr!("{} ms", outcome.elapsed_ms).into(),
            status: if outcome.passed { 1 } else { 2 },
        },
    }
}

impl App {
    /// Opens the self-test dialog from Settings and starts a fresh run.
    pub(super) fn open_self_test(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_settings_open(false);
        ui.global::<SelfTest>().set_open(true);
        self.run_self_test();
    }

    /// Runs every probe in parallel, streaming each row into the dialog as it lands.
    pub(super) fn run_self_test(self: &Rc<Self>) {
        let probes = Probe::all();
        let initial: Vec<SelfTestRow> = probes.iter().map(|p| probe_row(p, None)).collect();
        let (expected, counter, rows) = {
            let mut state = self.self_test.borrow_mut();
            if let Some(old) = state.task.take() {
                old.abort();
            }
            let expected = state.generation.fetch_add(1, Ordering::AcqRel) + 1;
            state.results.clear();
            state.rows = Rc::new(VecModel::from(initial));
            (
                expected,
                Arc::clone(&state.generation),
                Rc::clone(&state.rows),
            )
        };

        let ui = self.ui();
        let global = ui.global::<SelfTest>();
        global.set_rows(ModelRc::from(rows));
        global.set_done(false);

        let api = self.api.clone();
        let weak_ui = self.ui.clone();
        let progress_counter = Arc::clone(&counter);
        let task = self.spawn(
            async move {
                self_test::run_probes(&api, probes, move |index, probe, outcome| {
                    let row = probe_row(probe, Some(outcome));
                    let counter = Arc::clone(&progress_counter);
                    let _ = weak_ui.upgrade_in_event_loop(move |ui| {
                        if counter.load(Ordering::Acquire) == expected {
                            ui.global::<SelfTest>().get_rows().set_row_data(index, row);
                        }
                    });
                })
                .await
            },
            move |app, results| {
                let mut state = app.self_test.borrow_mut();
                if state.generation.load(Ordering::Acquire) != expected {
                    return;
                }
                state.task = None;
                // Sync every slot so a panicking probe's failure shows too.
                for (index, (probe, outcome)) in results.iter().enumerate() {
                    state
                        .rows
                        .set_row_data(index, probe_row(probe, Some(outcome)));
                }
                state.results = results;
                drop(state);
                app.ui().global::<SelfTest>().set_done(true);
            },
        );
        self.self_test.borrow_mut().task = Some(task);
    }

    /// Copies the formatted plain-text self-test report to the Windows clipboard.
    pub(super) fn copy_self_test(self: &Rc<Self>) {
        let report = {
            let state = self.self_test.borrow();
            if state.results.is_empty() {
                return;
            }
            self_test::format_report(&state.results, time::OffsetDateTime::now_utc())
        };
        match crate::platform::clipboard::set_text(&report) {
            Ok(()) => self.toast(tr!("Copied")),
            Err(e) => self.toast(tr!("Couldn't copy the report: {}", e)),
        }
    }

    /// Closes the dialog and cancels any probes still running.
    pub(super) fn close_self_test(&self) {
        {
            let mut state = self.self_test.borrow_mut();
            state.generation.fetch_add(1, Ordering::AcqRel);
            if let Some(task) = state.task.take() {
                task.abort();
            }
        }
        self.ui().global::<SelfTest>().set_open(false);
    }

    /// Drops rows and results once the close animation finishes.
    pub(super) fn self_test_closed(&self) {
        let ui = self.ui();
        let global = ui.global::<SelfTest>();
        if !global.get_open() {
            global.set_rows(ModelRc::default());
            global.set_done(false);
            let mut state = self.self_test.borrow_mut();
            state.results.clear();
            state.rows = Rc::new(VecModel::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_testing_and_settled_probe_rows() {
        let probe = Probe::Network;
        let pending = probe_row(&probe, None);
        assert_eq!(pending.title, "Network");
        assert_eq!(pending.status, 0);
        assert!(pending.detail.is_empty());

        let pass = Outcome {
            passed: true,
            summary: "Reached YouTube.".into(),
            detail: "204".into(),
            elapsed_ms: 35,
        };
        let row = probe_row(&probe, Some(&pass));
        assert_eq!(row.status, 1);
        assert_eq!(row.summary, "Reached YouTube.");
        assert_eq!(row.detail, "204");
        assert_eq!(row.elapsed, "35 ms");

        let fail = Outcome {
            passed: false,
            ..pass
        };
        assert_eq!(probe_row(&probe, Some(&fail)).status, 2);
    }
}
