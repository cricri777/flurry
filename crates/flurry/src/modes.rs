use crate::detail::{LINEAGE, Line};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Normal,
    Insert,
    Command,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tab {
    Users,
    Roles,
    Warehouses,
}

impl Tab {
    pub const ALL: [Tab; 3] = [Tab::Users, Tab::Roles, Tab::Warehouses];

    pub fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Focus {
    List,
    Detail,
}

/// A related entity the detail pane can open.
#[derive(Clone, PartialEq, Debug)]
pub struct Link {
    pub tab: Tab,
    pub name: String,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Picker {
    pub profiles: Vec<String>,
    pub cursor: usize,
    /// Chooses the synced profile to show instead of the connection to sync.
    pub view: bool,
}

/// The window listing the last sync's timings.
#[derive(Clone, PartialEq, Debug)]
pub struct LogView {
    pub lines: Vec<String>,
    pub cursor: usize,
    /// First visible row, kept between renders.
    pub top: usize,
}

impl LogView {
    /// Opens on the last line, where the summary is.
    pub fn new(lines: Vec<String>) -> Self {
        LogView {
            cursor: lines.len().saturating_sub(1),
            lines,
            top: 0,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct SyncStatus {
    pub profile: String,
    pub lines: Vec<String>,
    pub finished: bool,
    /// Collection steps completed so far.
    pub done: usize,
    /// Collection step in progress, if any.
    pub phase: Option<String>,
    /// Whether the log window is open; otherwise the sync runs behind the normal views.
    pub shown: bool,
}

impl SyncStatus {
    pub fn new(profile: String) -> Self {
        SyncStatus {
            lines: vec![format!("Connecting with profile {profile}...")],
            profile,
            finished: false,
            done: 0,
            phase: None,
            shown: true,
        }
    }

    /// Appends a log line; a "Collecting <what>..." line starts the next step.
    pub fn log(&mut self, line: String) {
        if let Some(what) = line.strip_prefix("Collecting ") {
            if self.phase.is_some() {
                self.done += 1;
            }
            self.phase = what.split(['.', '(']).next().map(|w| w.trim().to_string());
        }
        self.lines.push(line);
    }

    pub fn finish(&mut self, ok: bool) {
        if self.phase.take().is_some() && ok {
            self.done += 1;
        }
        self.finished = true;
    }
}

// Where the user was before following a link.
#[derive(Clone, Debug)]
struct View {
    tab: Tab,
    cursor: usize,
    filter: String,
    detail_filter: String,
    scroll: usize,
}

#[derive(Clone, Debug)]
pub struct State {
    pub mode: Mode,
    pub tab: Tab,
    pub focus: Focus,
    /// List cursor of each tab, indexed by `Tab::index`.
    pub cursors: [usize; 3],
    /// Selected detail line.
    pub scroll: usize,
    /// First visible row of the list and of the detail pane, kept between renders.
    pub list_top: usize,
    pub detail_top: usize,
    pub buffer: String,
    /// Name search applied to the active list.
    pub filter: String,
    /// Search applied to the detail lines, only while the details have focus.
    pub detail_filter: String,
    /// Detail lines matching `detail_filter`, without their headers; set by the caller.
    pub hits: Vec<usize>,
    /// Entity a followed link opens; the caller resolves it with `resolve`.
    pub goto: Option<String>,
    /// One-shot message for the status line.
    pub notice: Option<String>,
    pub picker: Option<Picker>,
    pub log: Option<LogView>,
    /// `:logs` was entered; the caller reads the timings and opens `log`.
    pub open_logs: bool,
    pub sync: Option<String>,
    /// Synced profile the caller should show next.
    pub view: Option<String>,
    /// Name of the profile being shown, for the list title.
    pub profile: String,
    pub sync_status: Option<SyncStatus>,
    /// Animation frame counter, advanced by the event loop while a sync runs.
    pub tick: usize,
    /// Grant types unfolded in the role details; kept when moving between roles.
    pub expanded: Vec<String>,
    history: Vec<View>,
    /// A first `g` was pressed; a second one jumps to the top.
    pending_g: bool,
    pub quit: bool,
}

impl State {
    pub fn new(tab: Tab) -> Self {
        State {
            mode: Mode::Normal,
            tab,
            focus: Focus::List,
            cursors: [0; 3],
            scroll: 0,
            list_top: 0,
            detail_top: 0,
            buffer: String::new(),
            filter: String::new(),
            detail_filter: String::new(),
            hits: Vec::new(),
            goto: None,
            notice: None,
            picker: None,
            log: None,
            open_logs: false,
            view: None,
            profile: String::new(),
            sync: None,
            sync_status: None,
            tick: 0,
            expanded: Vec::new(),
            history: Vec::new(),
            pending_g: false,
            quit: false,
        }
    }

    pub fn cursor(&self) -> usize {
        self.cursors[self.tab.index()]
    }

    fn switch(&mut self, tab: Tab) {
        self.tab = tab;
        self.focus = Focus::List;
        self.scroll = 0;
        self.filter.clear();
        self.detail_filter.clear();
    }

    fn follow(&mut self, link: &Link) {
        self.history.push(View {
            tab: self.tab,
            cursor: self.cursor(),
            filter: self.filter.clone(),
            detail_filter: self.detail_filter.clone(),
            scroll: self.scroll,
        });
        self.switch(link.tab);
        self.focus = Focus::Detail;
        self.goto = Some(link.name.clone());
    }

    // The search of the focused pane.
    fn search_text(&self) -> &str {
        match self.focus {
            Focus::List => &self.filter,
            Focus::Detail => &self.detail_filter,
        }
    }

    // Selects the next or previous search match of the focused pane, wrapping around.
    fn next_match(&mut self, forward: bool, size: usize) {
        if self.search_text().is_empty() {
            return;
        }
        match self.focus {
            Focus::List if size > 0 => {
                let step = if forward { 1 } else { size - 1 };
                self.cursors[self.tab.index()] = (self.cursor() + step) % size;
                self.scroll = 0;
            }
            Focus::List => {}
            Focus::Detail => {
                let hit = if forward {
                    let next = self.hits.iter().find(|&&i| i > self.scroll);
                    next.or(self.hits.first())
                } else {
                    let previous = self.hits.iter().rfind(|&&i| i < self.scroll);
                    previous.or(self.hits.last())
                };
                self.scroll = hit.copied().unwrap_or(self.scroll);
            }
        }
    }

    // Gives the list the focus back, dropping the detail search.
    fn focus_list(&mut self) {
        if !self.detail_filter.is_empty() {
            self.detail_filter.clear();
            self.scroll = 0;
        }
        self.focus = Focus::List;
    }

    // Opens or closes the lineage tree of the selected role.
    fn set_lineage(&mut self, open: bool) {
        if self.tab == Tab::Roles && self.focus == Focus::Detail {
            self.expanded.retain(|f| f != LINEAGE);
            if open {
                self.expanded.push(LINEAGE.into());
            }
        }
    }

    fn toggle(&mut self, fold: &str) {
        match self.expanded.iter().position(|f| f == fold) {
            Some(i) => _ = self.expanded.remove(i),
            None => self.expanded.push(fold.to_string()),
        }
    }

    fn back(&mut self) {
        if let Some(v) = self.history.pop() {
            (self.tab, self.filter, self.scroll) = (v.tab, v.filter, v.scroll);
            self.detail_filter = v.detail_filter;
            self.cursors[v.tab.index()] = v.cursor;
            self.focus = Focus::Detail;
        }
    }

    /// Moves the cursor to the followed entity in the unfiltered `items`, or goes back if it is missing.
    pub fn resolve(&mut self, items: &[String]) {
        let Some(name) = self.goto.take() else {
            return;
        };
        match items.iter().position(|i| *i == name) {
            Some(i) => self.cursors[self.tab.index()] = i,
            None => {
                self.back();
                self.notice = Some(format!("{name} is not in the snapshot"));
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum Key {
    Char(char),
    Up,
    Down,
    Left,
    Right,
    Tab,
    BackTab,
    Esc,
    Enter,
    Backspace,
    /// `Ctrl+o`: back to where the last followed link was opened.
    Back,
    HalfDown,
    /// Also clears the input line while typing.
    HalfUp,
    PageDown,
    PageUp,
    /// `Ctrl+w`: deletes the last word of the input line.
    DeleteWord,
}

// Pure transition so mode behavior is testable without a terminal; `size` is the length of the focused pane
// and `line` the selected detail line.
pub fn handle_key(mut s: State, key: Key, size: usize, page: usize, line: Option<&Line>) -> State {
    let last = size.saturating_sub(1);
    let i = s.tab.index();
    let pending_g = std::mem::take(&mut s.pending_g);
    let next = Tab::ALL[(i + 1) % 3];
    let prev = Tab::ALL[(i + 2) % 3];
    s.notice = None;
    if let Some(status) = s.sync_status.as_mut() {
        let (finished, shown) = (status.finished, status.shown);
        if shown {
            match key {
                Key::Char('x') | Key::Esc | Key::Char('q') | Key::Enter if finished => {
                    s.sync_status = None
                }
                Key::Char('x') | Key::Esc | Key::Char('q') => {
                    s.sync_status = None;
                    s.notice = Some("Sync cancelled".into());
                }
                Key::Char('b') => status.shown = false,
                _ => {}
            }
            return s;
        }
        match key {
            Key::Char('R') if s.mode == Mode::Normal => {
                status.shown = true;
                return s;
            }
            Key::Char('x') if s.mode == Mode::Normal => {
                s.sync_status = None;
                s.notice = Some("Sync cancelled".into());
                return s;
            }
            _ => {}
        }
    }
    if let Some(log) = s.log.as_mut() {
        let last = log.lines.len().saturating_sub(1);
        match key {
            Key::Char('g') if pending_g => log.cursor = 0,
            Key::Char('g') => s.pending_g = true,
            Key::Char('G') => log.cursor = last,
            Key::Char('j') | Key::Down => log.cursor = (log.cursor + 1).min(last),
            Key::Char('k') | Key::Up => log.cursor = log.cursor.saturating_sub(1),
            Key::HalfDown | Key::HalfUp | Key::PageDown | Key::PageUp => {
                log.cursor = jump(key, log.cursor, page, last)
            }
            Key::Esc | Key::Char('q') => s.log = None,
            _ => {}
        }
        return s;
    }
    if let Some(picker) = s.picker.as_mut() {
        let last = picker.profiles.len().saturating_sub(1);
        match key {
            Key::Char('g') if pending_g => picker.cursor = 0,
            Key::Char('g') => s.pending_g = true,
            Key::Char('G') => picker.cursor = last,
            Key::Char('j') | Key::Down => picker.cursor = (picker.cursor + 1).min(last),
            Key::Char('k') | Key::Up => picker.cursor = picker.cursor.saturating_sub(1),
            Key::HalfDown | Key::HalfUp | Key::PageDown | Key::PageUp => {
                picker.cursor = jump(key, picker.cursor, page, last)
            }
            Key::Enter => {
                let chosen = picker.profiles.get(picker.cursor).cloned();
                if picker.view {
                    s.view = chosen;
                } else {
                    s.sync = chosen;
                }
                s.picker = None;
            }
            Key::Esc | Key::Char('q') => s.picker = None,
            _ => {}
        }
        return s;
    }
    match (s.mode, key) {
        (Mode::Normal, Key::Char('j') | Key::Down) => move_to(&mut s, |n| (n + 1).min(last)),
        (Mode::Normal, Key::Char('k') | Key::Up) => move_to(&mut s, |n| n.saturating_sub(1)),
        (Mode::Normal, Key::HalfDown | Key::HalfUp | Key::PageDown | Key::PageUp) => {
            move_to(&mut s, |n| jump(key, n, page, last))
        }
        (Mode::Normal, Key::Char('g')) if pending_g => move_to(&mut s, |_| 0),
        (Mode::Normal, Key::Char('g')) => s.pending_g = true,
        (Mode::Normal, Key::Char('G')) => move_to(&mut s, |_| last),
        (Mode::Normal, Key::Char(c @ ('n' | 'N'))) => s.next_match(c == 'n', size),
        (Mode::Normal, Key::Char('q')) => s.quit = true,
        (Mode::Normal, Key::Char('/')) => {
            (s.mode, s.buffer) = (Mode::Insert, s.search_text().to_string())
        }
        (Mode::Normal, Key::Char(':')) => (s.mode, s.buffer) = (Mode::Command, String::new()),
        (Mode::Normal, Key::Tab) => s.switch(next),
        (Mode::Normal, Key::BackTab) => s.switch(prev),
        (Mode::Normal, Key::Char(c @ '1'..='3')) => s.switch(Tab::ALL[c as usize - '1' as usize]),
        (Mode::Normal, Key::Char('l' | ' ') | Key::Right | Key::Enter) => match (s.focus, line) {
            (Focus::Detail, Some(Line { fold: Some(f), .. })) => {
                if s.detail_filter.is_empty() {
                    s.toggle(f)
                }
            }
            (Focus::Detail, Some(Line { link: Some(l), .. })) => s.follow(l),
            _ if matches!(key, Key::Char(' ')) => {}
            _ => s.focus = Focus::Detail,
        },
        (Mode::Normal, Key::Char('L')) => s.set_lineage(true),
        (Mode::Normal, Key::Char('H')) => s.set_lineage(false),
        (Mode::Normal, Key::Backspace | Key::Back) => s.back(),
        (Mode::Normal, Key::Char('h') | Key::Left) => s.focus_list(),
        (Mode::Normal, Key::Esc) if !s.detail_filter.is_empty() => {
            s.detail_filter.clear();
            s.scroll = 0;
        }
        (Mode::Normal, Key::Esc) if s.focus == Focus::Detail => s.focus = Focus::List,
        (Mode::Normal, Key::Esc) => {
            s.filter.clear();
            s.cursors[i] = 0;
        }
        (Mode::Normal, _) => {}
        (Mode::Insert, Key::Esc) => {
            s.buffer.clear();
            search(&mut s);
            s.mode = Mode::Normal;
        }
        (Mode::Command, Key::Esc) => (s.mode, s.buffer) = (Mode::Normal, String::new()),
        (Mode::Insert, Key::Enter) => {
            s.mode = Mode::Normal;
            // Lands on the first match rather than on the header above it.
            if s.focus == Focus::Detail && !s.detail_filter.is_empty() {
                s.scroll = s.hits.first().copied().unwrap_or(0);
            }
        }
        (Mode::Command, Key::Enter) => {
            s.quit = matches!(s.buffer.as_str(), "q" | "quit");
            s.open_logs = s.buffer == "logs";
            (s.mode, s.buffer) = (Mode::Normal, String::new());
        }
        (_, Key::Backspace) => {
            s.buffer.pop();
            search(&mut s);
        }
        (_, Key::DeleteWord) => {
            let word = |c: char| !c.is_whitespace();
            let kept = s.buffer.trim_end().trim_end_matches(word).len();
            s.buffer.truncate(kept);
            search(&mut s);
        }
        (_, Key::HalfUp) => {
            s.buffer.clear();
            search(&mut s);
        }
        (_, Key::Char(c)) => {
            s.buffer.push(c);
            search(&mut s);
        }
        _ => {}
    }
    s
}

fn jump(key: Key, from: usize, page: usize, last: usize) -> usize {
    let full = page.max(1);
    let half = (page / 2).max(1);
    match key {
        Key::HalfDown => (from + half).min(last),
        Key::PageDown => (from + full).min(last),
        Key::HalfUp => from.saturating_sub(half),
        Key::PageUp => from.saturating_sub(full),
        _ => from,
    }
}

// Moves the list cursor, or scrolls the detail pane when it has focus.
fn move_to(s: &mut State, f: impl Fn(usize) -> usize) {
    match s.focus {
        Focus::List => {
            let i = s.tab.index();
            s.cursors[i] = f(s.cursors[i]);
            s.scroll = 0;
        }
        Focus::Detail => s.scroll = f(s.scroll),
    }
}

// Typing in search mode filters the focused pane live.
fn search(s: &mut State) {
    if s.mode != Mode::Insert {
        return;
    }
    match s.focus {
        Focus::List => {
            s.filter = s.buffer.clone();
            s.cursors[s.tab.index()] = 0;
        }
        Focus::Detail => s.detail_filter = s.buffer.clone(),
    }
    s.scroll = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start() -> State {
        State::new(Tab::Roles)
    }

    fn linked(link: Link) -> Line {
        Line {
            text: String::new(),
            link: Some(link),
            fold: None,
        }
    }

    fn press(s: State, keys: &[Key]) -> State {
        press_long(s, keys, 3, 4)
    }

    fn press_long(s: State, keys: &[Key], size: usize, page: usize) -> State {
        keys.iter()
            .fold(s, |s, k| handle_key(s, *k, size, page, None))
    }

    #[test]
    fn gg_jumps_to_the_top_of_the_list_and_of_the_details() {
        let s = press_long(
            start(),
            &[Key::Char('G'), Key::Char('g'), Key::Char('g')],
            20,
            10,
        );
        assert_eq!(s.cursor(), 0);
        let mut s = press_long(start(), &[Key::Right], 20, 10);
        s = press_long(s, &[Key::Char('G'), Key::Char('g'), Key::Char('g')], 20, 10);
        assert_eq!(s.scroll, 0);
        // A single g, or g split by another key, stays put.
        let s = press_long(
            start(),
            &[
                Key::Char('G'),
                Key::Char('g'),
                Key::Char('k'),
                Key::Char('g'),
            ],
            20,
            10,
        );
        assert_eq!(s.cursor(), 18);
    }

    #[test]
    fn gg_jumps_to_the_top_of_the_profile_picker() {
        let mut s = start();
        s.picker = Some(Picker {
            profiles: vec!["a".into(), "b".into(), "c".into()],
            cursor: 2,
            view: true,
        });
        let s = press(s, &[Key::Char('g'), Key::Char('g')]);
        assert_eq!(s.picker.unwrap().cursor, 0);
    }

    #[test]
    fn half_and_full_pages_move_down_and_clamp_at_the_last_row() {
        let s = press_long(start(), &[Key::HalfDown], 20, 10);
        assert_eq!(s.cursor(), 5);
        let s = press_long(s, &[Key::PageDown], 20, 10);
        assert_eq!(s.cursor(), 15);
        let s = press_long(s, &[Key::PageDown, Key::HalfDown], 20, 10);
        assert_eq!(s.cursor(), 19);
    }

    #[test]
    fn half_and_full_pages_move_up_and_clamp_at_the_first_row() {
        let s = press_long(start(), &[Key::PageDown, Key::PageDown], 30, 10);
        assert_eq!(s.cursor(), 20);
        let s = press_long(s, &[Key::HalfUp], 30, 10);
        assert_eq!(s.cursor(), 15);
        let s = press_long(s, &[Key::PageUp], 30, 10);
        assert_eq!(s.cursor(), 5);
        let s = press_long(s, &[Key::PageUp, Key::HalfUp], 30, 10);
        assert_eq!(s.cursor(), 0);
    }

    #[test]
    fn a_page_of_one_row_still_moves_by_one_row() {
        let s = press_long(start(), &[Key::HalfDown, Key::HalfDown], 20, 1);
        assert_eq!(s.cursor(), 2);
        let s = press_long(s, &[Key::HalfUp], 20, 0);
        assert_eq!(s.cursor(), 1);
    }

    #[test]
    fn page_keys_scroll_the_details_when_they_have_focus() {
        let s = press_long(start(), &[Key::Char('l'), Key::HalfDown], 20, 10);
        assert_eq!((s.focus, s.scroll, s.cursor()), (Focus::Detail, 5, 0));
        let s = press_long(s, &[Key::PageUp], 20, 10);
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn page_keys_do_nothing_while_typing_a_search() {
        let s = press_long(
            start(),
            &[Key::Char('/'), Key::PageDown, Key::HalfDown],
            20,
            10,
        );
        assert_eq!(
            (s.cursor(), s.buffer.as_str(), s.filter.as_str()),
            (0, "", "")
        );
    }

    #[test]
    fn page_keys_move_the_picker_cursor_and_clamp() {
        let mut s = with_picker(0);
        s.picker.as_mut().unwrap().profiles = (0..10).map(|n| n.to_string()).collect();
        let s = press_long(s, &[Key::HalfDown], 3, 4);
        assert_eq!(s.picker.as_ref().map(|p| p.cursor), Some(2));
        let s = press_long(s, &[Key::PageDown, Key::PageDown, Key::PageDown], 3, 4);
        assert_eq!(s.picker.as_ref().map(|p| p.cursor), Some(9));
        let s = press_long(s, &[Key::PageUp, Key::HalfUp], 3, 4);
        assert_eq!(s.picker.as_ref().map(|p| p.cursor), Some(3));
        let s = press_long(s, &[Key::PageUp, Key::PageUp], 3, 4);
        assert_eq!(s.picker.as_ref().map(|p| p.cursor), Some(0));
    }

    #[test]
    fn j_and_k_move_within_bounds() {
        let s = press(
            start(),
            &[
                Key::Char('k'),
                Key::Char('j'),
                Key::Down,
                Key::Down,
                Key::Char('j'),
            ],
        );
        assert_eq!(s.cursor(), 2);
        let s = press(s, &[Key::Up, Key::Char('k'), Key::Char('k')]);
        assert_eq!(s.cursor(), 0);
    }

    #[test]
    fn slash_and_colon_enter_modes_and_collect_text() {
        let s = press(
            start(),
            &[
                Key::Char('/'),
                Key::Char('a'),
                Key::Char('b'),
                Key::Backspace,
            ],
        );
        assert_eq!((s.mode, s.buffer.as_str()), (Mode::Insert, "a"));
        let s = press(start(), &[Key::Char(':'), Key::Char('x')]);
        assert_eq!((s.mode, s.buffer.as_str()), (Mode::Command, "x"));
    }

    #[test]
    fn search_filters_live_and_esc_clears_it() {
        let s = press(start(), &[Key::Char('/'), Key::Char('x')]);
        assert_eq!(s.filter, "x");
        let s = press(s, &[Key::Enter]);
        assert_eq!((s.mode, s.filter.as_str()), (Mode::Normal, "x"));
        let s = press(s, &[Key::Esc]);
        assert_eq!(s.filter, "");
    }

    #[test]
    fn ctrl_w_deletes_a_word_and_ctrl_u_the_whole_search() {
        let typed = "/data read  ".chars().map(Key::Char).collect::<Vec<_>>();
        let s = press(start(), &typed);
        let s = press(s, &[Key::DeleteWord]);
        assert_eq!((s.mode, s.filter.as_str()), (Mode::Insert, "data "));
        let s = press(s, &[Key::DeleteWord, Key::DeleteWord]);
        assert_eq!(s.filter, "");
        let s = press(s, &[Key::Char('é'), Key::Char('x'), Key::HalfUp]);
        assert_eq!((s.mode, s.filter.as_str()), (Mode::Insert, ""));
    }

    #[test]
    fn search_in_the_details_leaves_the_list_alone() {
        let s = press(
            start(),
            &[
                Key::Char('j'),
                Key::Char('l'),
                Key::Char('/'),
                Key::Char('x'),
            ],
        );
        assert_eq!((s.detail_filter.as_str(), s.filter.as_str()), ("x", ""));
        assert_eq!(s.cursor(), 1);
        let s = press(s, &[Key::Enter, Key::Esc]);
        assert_eq!((s.focus, s.detail_filter.as_str()), (Focus::Detail, ""));
        let s = press(s, &[Key::Char('/'), Key::Char('x'), Key::Enter]);
        let s = press(s, &[Key::Char('h')]);
        assert_eq!((s.focus, s.detail_filter.as_str()), (Focus::List, ""));
    }

    #[test]
    fn n_cycles_through_the_matches_of_the_focused_pane() {
        let s = press(start(), &[Key::Char('j'), Key::Char('n')]);
        assert_eq!(s.cursor(), 1);
        let s = press(start(), &[Key::Char('/'), Key::Char('x'), Key::Enter]);
        let s = press(s, &[Key::Char('N')]);
        assert_eq!(s.cursor(), 2);
        let s = press(s, &[Key::Char('n')]);
        assert_eq!(s.cursor(), 0);
        let mut s = press(start(), &[Key::Char('l'), Key::Char('/'), Key::Char('x')]);
        s.hits = vec![1, 3];
        let s = press(s, &[Key::Enter]);
        assert_eq!(s.scroll, 1);
        let s = press(s, &[Key::Char('n')]);
        assert_eq!(s.scroll, 3);
        let s = press(s, &[Key::Char('n')]);
        assert_eq!(s.scroll, 1);
        let s = press(s, &[Key::Char('N')]);
        assert_eq!(s.scroll, 3);
    }

    #[test]
    fn movement_keys_are_text_in_insert_mode() {
        let s = press(start(), &[Key::Char('/'), Key::Char('j')]);
        assert_eq!((s.cursor(), s.buffer.as_str()), (0, "j"));
    }

    #[test]
    fn tabs_cycle_and_keep_their_own_cursor() {
        let s = press(start(), &[Key::Char('j'), Key::Tab]);
        assert_eq!((s.tab, s.cursor()), (Tab::Warehouses, 0));
        let s = press(s, &[Key::Tab, Key::BackTab, Key::BackTab]);
        assert_eq!((s.tab, s.cursor()), (Tab::Roles, 1));
        let s = press(s, &[Key::Char('1')]);
        assert_eq!((s.tab, s.cursor()), (Tab::Users, 0));
    }

    #[test]
    fn detail_focus_scrolls_instead_of_moving_the_cursor() {
        let s = press(start(), &[Key::Char('l'), Key::Char('j')]);
        assert_eq!((s.focus, s.scroll, s.cursor()), (Focus::Detail, 1, 0));
        let s = press(s, &[Key::Esc]);
        assert_eq!(s.focus, Focus::List);
    }

    #[test]
    fn quit_comes_from_q_or_the_quit_command() {
        assert!(press(start(), &[Key::Char('q')]).quit);
        let s = press(start(), &[Key::Char(':'), Key::Char('q'), Key::Enter]);
        assert!(s.quit);
        let s = press(start(), &[Key::Char('/'), Key::Char('q'), Key::Enter]);
        assert!(!s.quit);
    }

    #[test]
    fn enter_or_space_on_a_fold_toggles_it_and_keeps_it_across_roles() {
        let fold = Line {
            text: String::new(),
            link: None,
            fold: Some("TABLE".into()),
        };
        let s = press(start(), &[Key::Char('l')]);
        let s = handle_key(s, Key::Enter, 3, 4, Some(&fold));
        assert_eq!(s.expanded, ["TABLE"]);
        assert_eq!(s.focus, Focus::Detail);
        let s = press(s, &[Key::Char('h'), Key::Char('j'), Key::Char('l')]);
        assert_eq!(s.expanded, ["TABLE"]);
        let s = handle_key(s, Key::Char(' '), 3, 4, Some(&fold));
        assert!(s.expanded.is_empty());
    }

    #[test]
    fn capital_l_and_h_open_and_close_the_lineage_in_a_role_detail() {
        let s = press(start(), &[Key::Char('L')]);
        assert!(s.expanded.is_empty());
        let s = press(s, &[Key::Char('l'), Key::Char('L'), Key::Char('L')]);
        assert_eq!(s.expanded, [LINEAGE]);
        let s = press(s, &[Key::Char('H')]);
        assert!(s.expanded.is_empty());
        let s = press(State::new(Tab::Users), &[Key::Char('l'), Key::Char('L')]);
        assert!(s.expanded.is_empty());
    }

    #[test]
    fn following_a_link_opens_the_entity_and_back_returns() {
        let link = Link {
            tab: Tab::Warehouses,
            name: "WH_B".into(),
        };
        let s = press(start(), &[Key::Char('j'), Key::Char('l'), Key::Char('j')]);
        let mut s = handle_key(s, Key::Enter, 3, 4, Some(&linked(link)));
        assert_eq!(
            (s.tab, s.focus, s.goto.as_deref()),
            (Tab::Warehouses, Focus::Detail, Some("WH_B"))
        );
        s.resolve(&["WH_A".into(), "WH_B".into()]);
        assert_eq!((s.cursor(), s.scroll, s.goto.clone()), (1, 0, None));
        let s = press(s, &[Key::Back]);
        assert_eq!(
            (s.tab, s.cursor(), s.scroll, s.focus),
            (Tab::Roles, 1, 1, Focus::Detail)
        );
        // An empty history leaves the view as it is.
        let s = press(s, &[Key::Backspace]);
        assert_eq!((s.tab, s.cursor()), (Tab::Roles, 1));
    }

    fn with_picker(cursor: usize) -> State {
        let mut s = start();
        s.picker = Some(Picker {
            profiles: vec!["dev".into(), "prod".into()],
            cursor,
            view: false,
        });
        s
    }

    #[test]
    fn picker_moves_within_bounds_and_enter_chooses_the_profile() {
        let s = press(
            with_picker(0),
            &[Key::Char('k'), Key::Char('j'), Key::Down, Key::Enter],
        );
        assert_eq!((s.sync.as_deref(), s.picker), (Some("prod"), None));
    }

    #[test]
    fn view_picker_chooses_the_profile_to_show_without_syncing() {
        let mut s = with_picker(0);
        s.picker.as_mut().unwrap().view = true;
        let s = press(s, &[Key::Char('j'), Key::Enter]);
        assert_eq!(
            (s.view.as_deref(), s.sync, s.picker),
            (Some("prod"), None, None)
        );
    }

    fn syncing(shown: bool) -> State {
        let mut s = start();
        s.sync_status = Some(SyncStatus {
            shown,
            ..SyncStatus::new("dev".into())
        });
        s
    }

    #[test]
    fn open_sync_window_swallows_keys_and_b_hides_it_without_cancelling() {
        let s = press(syncing(true), &[Key::Char('R'), Key::Enter, Key::Tab]);
        assert!(s.sync_status.as_ref().is_some_and(|st| st.shown) && s.picker.is_none());
        let hidden = press(s, &[Key::Char('b')]);
        assert!(hidden.sync_status.is_some_and(|st| !st.shown));
    }

    #[test]
    fn finished_sync_window_closes_on_enter_esc_or_q() {
        for key in [Key::Enter, Key::Esc, Key::Char('q'), Key::Char('x')] {
            let mut s = syncing(true);
            s.sync_status.as_mut().unwrap().finish(true);
            let s = press(s, &[key]);
            assert!(s.sync_status.is_none() && s.notice.is_none() && !s.quit);
        }
    }

    #[test]
    fn esc_q_or_x_in_the_window_and_x_behind_the_views_cancel_a_running_sync() {
        for (shown, key) in [
            (true, Key::Esc),
            (true, Key::Char('q')),
            (true, Key::Char('x')),
            (false, Key::Char('x')),
        ] {
            let s = press(syncing(shown), &[key]);
            assert!(s.sync_status.is_none() && !s.quit);
            assert_eq!(s.notice.as_deref(), Some("Sync cancelled"));
        }
    }

    #[test]
    fn hidden_sync_keeps_navigation_and_r_reopens_the_window() {
        let s = press(syncing(false), &[Key::Tab]);
        assert_eq!(s.tab, Tab::Warehouses);
        assert!(s.sync_status.as_ref().is_some_and(|st| !st.shown));
        let s = press(s, &[Key::Char('R')]);
        assert!(s.sync_status.is_some_and(|st| st.shown) && s.picker.is_none());
    }

    #[test]
    fn hidden_sync_does_not_steal_typed_x_or_r() {
        let s = press(
            syncing(false),
            &[Key::Char('/'), Key::Char('x'), Key::Char('R')],
        );
        assert_eq!(s.buffer, "xR");
        assert!(s.sync_status.is_some());
    }

    #[test]
    fn collecting_lines_advance_the_progress_steps() {
        let mut st = SyncStatus::new("dev".into());
        assert_eq!((st.done, st.phase.as_deref()), (0, None));
        st.log("> SELECT 1".into());
        st.log("Collecting users...".into());
        st.log("Collecting user-role grants (can take a few minutes)...".into());
        assert_eq!(
            (st.done, st.phase.as_deref()),
            (1, Some("user-role grants"))
        );
        st.finish(true);
        assert_eq!((st.done, st.phase.as_deref(), st.finished), (2, None, true));
        let mut failed = SyncStatus::new("dev".into());
        failed.log("Collecting roles...".into());
        failed.finish(false);
        assert_eq!((failed.done, failed.finished), (0, true));
    }

    #[test]
    fn picker_swallows_other_keys_and_esc_cancels() {
        let s = press(with_picker(0), &[Key::Tab, Key::Char('/'), Key::Char('x')]);
        assert!(!s.quit && s.picker.is_some() && s.mode == Mode::Normal);
        assert!(press(s.clone(), &[Key::Esc]).picker.is_none());
        let s = press(s, &[Key::Char('q')]);
        assert!(s.picker.is_none() && s.sync.is_none() && !s.quit);
    }

    #[test]
    fn enter_without_a_link_only_focuses_the_details() {
        let s = press(start(), &[Key::Enter, Key::Enter]);
        assert_eq!((s.tab, s.focus, s.goto), (Tab::Roles, Focus::Detail, None));
    }

    #[test]
    fn a_missing_target_goes_back_with_a_notice() {
        let link = Link {
            tab: Tab::Users,
            name: "GHOST".into(),
        };
        let s = press(
            start(),
            &[Key::Char('/'), Key::Char('a'), Key::Enter, Key::Char('l')],
        );
        let mut s = handle_key(s, Key::Enter, 3, 4, Some(&linked(link)));
        s.resolve(&["JANE".into()]);
        assert_eq!((s.tab, s.filter.as_str()), (Tab::Roles, "a"));
        assert_eq!(s.notice.as_deref(), Some("GHOST is not in the snapshot"));
        assert_eq!(press(s, &[Key::Char('j')]).notice, None);
    }
}
