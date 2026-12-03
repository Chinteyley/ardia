use std::time::Duration;

use ardia_state::{Action, TabId};
use gpui::{AppContext as _, TestAppContext};

use super::support::Browser;
use crate::window::browser_window::{PAGE_FOCUS_RESTORE_WINDOW, PAGE_FOCUS_RETRY};

const FRAME: Duration = Duration::from_micros(16_667);
const SETTLE_FRAMES: usize = 20;
const WAIT_FRAMES: usize = 20;
const MAX_REBUILDING_FRAMES: usize = 1;

fn opened(cx: &mut TestAppContext, count: usize) -> (Browser, Vec<TabId>) {
    let browser = Browser::open(cx);
    let tabs: Vec<TabId> = (0..count)
        .map(|i| browser.new_tab(cx, &format!("https://focus{i}.test/page")))
        .collect();
    browser.redraw(cx);
    browser.settle_rows(cx);
    std::thread::sleep(PAGE_FOCUS_RESTORE_WINDOW + Duration::from_millis(50));
    frames_as_the_platform_asks(&browser, cx, 6);
    (browser, tabs)
}

fn frames_as_the_platform_asks(browser: &Browser, cx: &mut TestAppContext, frames: usize) -> u64 {
    rebuilds_per_frame(browser, cx, frames).iter().sum()
}

fn rebuilds_per_frame(browser: &Browser, cx: &mut TestAppContext, frames: usize) -> Vec<u64> {
    (0..frames)
        .map(|_| {
            let before = crate::sidebar::tab_row::rows_built();
            std::thread::sleep(FRAME);
            cx.executor().advance_clock(FRAME);
            cx.update_window(browser.handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
            })
            .expect("the window is open");
            cx.run_until_parked();
            crate::sidebar::tab_row::rows_built() - before
        })
        .collect()
}

fn waits(browser: &Browser, cx: &mut TestAppContext) -> bool {
    browser
        .handle
        .read_with(cx, |view, _| view.waits_for_page_focus())
        .expect("the window is open")
}

fn page_holds_focus(browser: &Browser, cx: &mut TestAppContext, tab: &TabId) -> bool {
    browser
        .handle
        .update(cx, |view, window, cx| {
            view.natives
                .focus_handle(tab, cx)
                .is_some_and(|handle| handle.is_focused(window))
        })
        .expect("the window is open")
}

#[gpui::test]
fn waiting_for_a_page_to_take_focus_does_not_redraw_the_list_each_frame(cx: &mut TestAppContext) {
    let (browser, tabs) = opened(cx, 8);
    browser.act(
        cx,
        Action::ActivateTab {
            tab: tabs[2].clone(),
        },
    );
    assert!(
        waits(&browser, cx),
        "the page has no view yet, so focus waits for it"
    );
    let settling = frames_as_the_platform_asks(&browser, cx, SETTLE_FRAMES);
    assert!(waits(&browser, cx), "still waiting inside the second");
    let waiting = rebuilds_per_frame(&browser, cx, WAIT_FRAMES);
    let rebuilding = waiting.iter().filter(|built| **built > 0).count();
    eprintln!(
        "rows built: {settling} in the activation's first {SETTLE_FRAMES} frames, {} in the next {WAIT_FRAMES} over {rebuilding} frames",
        waiting.iter().sum::<u64>()
    );
    assert!(
        rebuilding <= MAX_REBUILDING_FRAMES,
        "{rebuilding} of {WAIT_FRAMES} frames rebuilt rows while focus waited for the page ({waiting:?}); waiting must not redraw the list each frame"
    );
}

#[gpui::test]
fn focus_lands_on_the_page_once_its_view_is_ready(cx: &mut TestAppContext) {
    let (browser, tabs) = opened(cx, 4);
    let tab = tabs[1].clone();
    browser.act(cx, Action::ActivateTab { tab: tab.clone() });
    assert!(waits(&browser, cx));
    frames_as_the_platform_asks(&browser, cx, 10);
    assert!(!page_holds_focus(&browser, cx, &tab));
    browser.host.set_native_views(
        tab.clone(),
        Some(ardia_engine::NativeViewHandle(
            std::ptr::NonNull::<u8>::dangling().as_ptr().cast(),
        )),
        None,
    );
    let retry_frames = (PAGE_FOCUS_RETRY.as_micros() / FRAME.as_micros()) as usize + 3;
    frames_as_the_platform_asks(&browser, cx, retry_frames);
    assert!(
        page_holds_focus(&browser, cx, &tab),
        "the page takes focus within one retry of its view being ready"
    );
    assert!(!waits(&browser, cx));
}

#[gpui::test]
fn a_page_that_came_back_with_a_new_view_takes_focus_on_that_view(cx: &mut TestAppContext) {
    let (browser, tabs) = opened(cx, 4);
    let tab = tabs[1].clone();
    let view_at = |raw: usize| Some(ardia_engine::NativeViewHandle(raw as *mut std::ffi::c_void));
    let retry_frames = (PAGE_FOCUS_RETRY.as_micros() / FRAME.as_micros()) as usize + 3;
    browser
        .host
        .set_native_views(tab.clone(), view_at(0x1000), None);
    browser.act(cx, Action::ActivateTab { tab: tab.clone() });
    frames_as_the_platform_asks(&browser, cx, retry_frames);
    assert!(page_holds_focus(&browser, cx, &tab));
    browser.act(
        cx,
        Action::ActivateTab {
            tab: tabs[0].clone(),
        },
    );
    frames_as_the_platform_asks(&browser, cx, retry_frames);
    browser
        .host
        .set_native_views(tab.clone(), view_at(0x2000), None);
    browser.act(cx, Action::ActivateTab { tab: tab.clone() });
    frames_as_the_platform_asks(&browser, cx, retry_frames);
    assert!(
        page_holds_focus(&browser, cx, &tab),
        "an unloaded page reopens in a new view, and focus has to follow it there instead of the old one"
    );
    browser
        .host
        .set_native_views(tab.clone(), view_at(0x3000), None);
    browser.redraw(cx);
    frames_as_the_platform_asks(&browser, cx, 4);
    assert!(
        page_holds_focus(&browser, cx, &tab),
        "a page shown with focus that gets a new view, as when it changes engine, keeps focus on the new view"
    );
}
