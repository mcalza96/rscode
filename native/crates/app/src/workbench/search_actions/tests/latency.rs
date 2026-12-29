use std::time::{Duration, Instant};

use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;

use super::{run, search};

/// The time of a key in a file with Search view results, with the window's draw, and the same key once the results are
/// cleared: the difference is the Search view's share (`search_model_changed`). The key is typed on a line with matches,
/// so their lines change and the view draws its rows each time. Run in release on `main` and on the change:
/// `cargo gc test --release -p app -- --ignored typing_latency_with_search_view_results --nocapture`.
#[gpui::test]
#[ignore]
fn typing_latency_with_search_view_results(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = search("search-typing-latency", cx);
    // 20,000 results reach the cap of DEFAULT_MAX_SEARCH_RESULTS on what one search returns; 19,999 stay just under it.
    for (lines, per_line) in [(2_000, 3), (20_000, 1), (19_999, 1)] {
        let name = format!("large-{lines}.txt");
        let text: String = (0..lines).map(|line| format!("{} {line}\n", vec!["alpha beta"; per_line].join(" "))).collect();
        std::fs::write(dir.join(&name), text).unwrap();
        workbench.update_in(cx, |workbench, window, cx| workbench.open_file(dir.join(&name), true, window, cx));
        run(&workbench, "workbench.action.findInFiles", vec![json!({ "query": "alpha", "triggerSearch": true })], cx);
        let results = workbench.read_with(cx, |workbench, _| workbench.search.result.files.iter().find(|file| file.path == dir.join(&name)).map_or(0, |file| file.matches.len()));
        assert_eq!(results, lines * per_line, "every match of the file is in the results");
        workbench.update_in(cx, |workbench, window, cx| {
            let end = workbench.editors.active().unwrap().document().lines[lines / 2].chars().count();
            workbench.editors.active_mut().unwrap().set_selections(vec![crate::editor::Selection::caret(crate::editor::Position::new(lines / 2, end))]);
            window.focus(&workbench.editor_focus.clone(), cx);
        });
        cx.run_until_parked();
        let keys = |cx: &mut VisualTestContext| {
            for _ in 0..5 {
                cx.simulate_input("x");
                cx.update(|window, cx| drop(window.draw(cx)));
            }
            let mut times: Vec<Duration> = (0..60)
                .map(|_| {
                    let start = Instant::now();
                    cx.simulate_input("x");
                    cx.update(|window, cx| drop(window.draw(cx)));
                    start.elapsed()
                })
                .collect();
            times.sort();
            (times[times.len() / 2], times[times.len() * 95 / 100])
        };
        let (with_median, with_p95) = keys(cx);
        run(&workbench, "search.action.clearSearchResults", Vec::new(), cx);
        let (without_median, without_p95) = keys(cx);
        eprintln!("{lines} lines, {} results: with results median {with_median:?}, p95 {with_p95:?}; cleared median {without_median:?}, p95 {without_p95:?}; Search view share at the median {:?}", lines * per_line, with_median.saturating_sub(without_median));
        run(&workbench, "workbench.action.revertAndCloseActiveEditor", Vec::new(), cx);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
