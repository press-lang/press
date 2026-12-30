//! Terminal UI for `rho`: the no-argument command menu and the live progress
//! view for `rho build`. The build pipeline reports through [`Progress`]; the
//! interactive view (or a plain printer when stdout is not a terminal, e.g. CI)
//! consumes those updates.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::rho_agent::AgentEntry;
use crate::rho_plugin::pin_hint;
use press::environment::{EnvironmentStore, LanguageEnvironment};
use press::plugins::{self, InstallPlan};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};


mod agent_browser;
mod confirm;
mod environment;
mod manage;
mod menu;
mod pager;
mod plugin_manager;
mod progress;
mod prompt;

pub use agent_browser::*;
pub use confirm::*;
pub use environment::*;
pub use manage::*;
pub use menu::*;
pub use pager::*;
pub use plugin_manager::*;
pub use progress::*;
pub use prompt::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_line_matches_json_error_shape() {
        let line = timing_line("Generate LLVM IR", 12);
        assert!(line.contains("\"command\":\"build\""));
        assert!(line.contains("\"stage\":\"Generate LLVM IR\""));
        assert!(line.contains("\"duration_ms\":12"));
    }

    #[test]
    fn timing_line_escapes_stage_names() {
        let line = timing_line("a\"b\\c", 1);
        assert!(line.contains("\"stage\":\"a\\\"b\\\\c\""));
    }

    #[test]
    fn diagnostic_queue_keeps_order_and_drops_duplicates() {
        let mut queue = DiagnosticQueue::new();
        assert!(queue.is_empty());
        queue.push(Diagnostic {
            stage: Some("codegen".into()),
            message: "unknown variable: x".into(),
            file: Some("main.pressl".into()),
            line: Some(3),
        });
        queue.push(Diagnostic {
            stage: Some("link".into()),
            message: "gcc not found".into(),
            file: None,
            line: None,
        });
        // Exact repeat is ignored.
        queue.push(Diagnostic {
            stage: Some("codegen".into()),
            message: "unknown variable: x".into(),
            file: Some("main.pressl".into()),
            line: Some(3),
        });
        assert_eq!(queue.len(), 2);
        let lines = queue.render_text();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("[1/2]"));
        assert!(lines[0].contains("[codegen]"));
        assert!(lines[0].contains("main.pressl:3"));
        assert!(lines[1].contains("[2/2]"));
        assert!(lines[1].contains("[link]"));
    }

    #[test]
    fn progress_records_stage_durations_without_emitting() {
        let (progress, _rx) = Progress::new();
        assert!(progress.timings().is_empty());
        progress.step("first", || Ok::<(), String>(())).unwrap();
        progress
            .step("second", || Err::<(), String>("boom".into()))
            .unwrap_err();
        let stages: Vec<String> = progress
            .timings()
            .into_iter()
            .map(|(stage, _)| stage)
            .collect();
        assert_eq!(stages, vec!["first".to_string(), "second".to_string()]);
        assert_eq!(progress.failed_stage().as_deref(), Some("second"));
    }

    #[test]
    fn pager_navigates_and_reports_current() {
        let mut queue = DiagnosticQueue::new();
        queue.push(Diagnostic {
            stage: Some("codegen".into()),
            message: "unknown variable: x".into(),
            file: Some("main.pressl".into()),
            line: Some(3),
        });
        queue.push(Diagnostic {
            stage: Some("link".into()),
            message: "gcc not found".into(),
            file: None,
            line: None,
        });
        let mut view = PagerView::new(queue);
        assert_eq!(view.len(), 2);
        assert_eq!(view.current().unwrap().stage.as_deref(), Some("codegen"));
        view.next();
        assert_eq!(view.current().unwrap().stage.as_deref(), Some("link"));
        // next at the end stays put.
        view.next();
        assert_eq!(view.current().unwrap().stage.as_deref(), Some("link"));
        // prev wraps back.
        view.prev();
        assert_eq!(view.current().unwrap().stage.as_deref(), Some("codegen"));
        view.prev();
        assert_eq!(view.current().unwrap().stage.as_deref(), Some("codegen"));
    }

    #[test]
    fn pager_progress_diagnostic_push_is_shared() {
        let (progress, _rx) = Progress::new();
        progress.diagnostic(Diagnostic {
            stage: Some("codegen".into()),
            message: "boom".into(),
            file: Some("a.pressl".into()),
            line: Some(1),
        });
        progress.diagnostic(Diagnostic {
            stage: Some("codegen".into()),
            message: "boom".into(),
            file: Some("a.pressl".into()),
            line: Some(1),
        });
        let snap = progress.diagnostics();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap.items()[0].message, "boom");
    }

    #[test]
    fn render_text_numbers_one_over_total() {
        let mut queue = DiagnosticQueue::new();
        queue.push(Diagnostic {
            stage: None,
            message: "only one".into(),
            file: None,
            line: None,
        });
        let lines = queue.render_text();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("[1/1]"));
    }
}
