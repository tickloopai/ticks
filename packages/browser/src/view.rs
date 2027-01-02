//! The Browser Tick's card: the connection, the session's tabs, those the Agent works in marked,
//! and what waits for the user, inside the same frame as every Tick's, laid out for 30 columns and
//! 6 rows and using up to 12. The card tells the host how many rows its content needs, so it
//! shrinks when there is little to show and grows again with the tabs.

use ratatui::{
    Frame, Terminal,
    backend::Backend,
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use tick_market::{
    config::Settings,
    runtime::{self, EdgeLabels},
    viewport::CardRows,
};
use tick_provider::{
    error::{Error, Result},
    preferences::Language,
};
use tickloop_ui::format::{truncate, width, write_text};
use tokio::time::Instant;

use crate::{
    EXTENSION_STORE_URL, registration,
    relay::Tab,
    remote::Absence,
    tick::{Browser, Comeback, Connection, Notice, Setup},
    work::Mark,
};

/// The row of a tab the Agent works in, in the colours Tickloop flashes a row the Agent uses on a
/// dark background (its `UseFlashStrong` and `UseFlashSoft`). A Tick cannot learn whether the
/// background is dark or light, so the text has a colour of its own, which reads on both.
const WORK_STRONG: Color = Color::Rgb(70, 40, 130);
const WORK_SOFT: Color = Color::Rgb(36, 24, 92);
const WORK_TEXT: Color = Color::Rgb(255, 255, 255);
const OUTDATED_ROWS: usize = 2;

/// What the card shows besides the browser.
pub struct View {
    /// Whether the help overlay is open.
    pub help: bool,
    /// Whether the user is in the card, where its keys are worth showing.
    pub focused: bool,
    /// The rows the host was last told the content needs.
    pub told_rows: Option<u16>,
    /// The tabs the card lists, from the top: each one's row of the terminal and its id.
    pub tab_rows: Vec<(u16, i64)>,
}

impl View {
    /// The tab listed on the terminal's row `row`.
    pub fn tab_at(&self, row: u16) -> Option<i64> {
        self.tab_rows
            .iter()
            .find(|(listed, _)| *listed == row)
            .map(|(_, tab)| *tab)
    }

    /// The tab listed at `index` from the top, the first at 0.
    pub fn nth_tab(&self, index: usize) -> Option<i64> {
        self.tab_rows.get(index).map(|(_, tab)| *tab)
    }
}

impl Default for View {
    fn default() -> Self {
        Self {
            help: false,
            focused: !runtime::in_instance() || tick_market::terminal::has_focus(),
            told_rows: None,
            tab_rows: Vec::new(),
        }
    }
}

/// The frame's top edge and the bottom edge with its keys.
const FRAME_ROWS: u16 = 2;

/// Draws the card; the terminal writes only what changed since the last frame. First, when the
/// rows the content needs changed, tells the host, which then resizes the card within the rows
/// the Tick declared; the frame after that is drawn for the new size.
pub fn render<B: Backend + CardRows>(
    terminal: &mut Terminal<B>,
    browser: &Browser,
    view: &mut View,
    settings: &Settings,
    now: Instant,
) -> Result<()> {
    // A focus report a wait dropped still reached the terminal's record of the focus.
    if runtime::in_instance() {
        view.focused = tick_market::terminal::has_focus();
    }
    let settings = &Settings {
        key_hints: settings.key_hints && view.focused,
        ..settings.clone()
    };
    let columns = terminal
        .size()
        .map_err(|error| Error::usage(error.to_string()))?
        .width;
    let rows = wanted_rows(browser, view, settings, columns);
    if view.told_rows != Some(rows) {
        terminal
            .backend_mut()
            .want_rows(rows)
            .map_err(|error| Error::usage(error.to_string()))?;
        view.told_rows = Some(rows);
    }
    let mut tab_rows = Vec::new();
    terminal
        .draw(|frame| tab_rows = draw(frame, browser, view, settings, now))
        .map_err(|error| Error::usage(error.to_string()))?;
    view.tab_rows = tab_rows;
    Ok(())
}

/// The rows the card's content needs on a frame `columns` wide, the frame included: what it
/// shows with every tab and waiting item in view, whatever rows its terminal has now, so
/// the size the host gives never feeds back into what the card asks for.
pub fn wanted_rows(browser: &Browser, view: &View, settings: &Settings, columns: u16) -> u16 {
    let zh = settings.language == Language::ZhCn;
    let width = inner_area(Rect::new(0, 0, columns, u16::MAX)).width;
    let content = if view.help {
        wrapped_rows(&help_keys(zh).join("\n"), false, width)
    } else {
        match browser.connection() {
            Connection::Waiting => wrapped_rows(&waiting_text(browser, zh), true, width),
            Connection::Connecting => 1,
            Connection::Choose => wrapped_rows(&choose_text(browser, zh), true, width),
            Connection::Lost => wrapped_rows(&lost_text(browser, zh), true, width),
            Connection::Refused { message } => wrapped_rows(&message, true, width),
            Connection::Connected { .. } => connected_rows(browser),
        }
    };
    u16::try_from(content)
        .unwrap_or(u16::MAX)
        .saturating_add(FRAME_ROWS)
}

/// The rows `text` takes wrapped at `width`.
fn wrapped_rows(text: &str, trim: bool, width: u16) -> usize {
    Paragraph::new(text.to_owned())
        .wrap(Wrap { trim })
        .line_count(width)
}

/// Where the content goes inside a frame drawn over `area`.
fn inner_area(area: Rect) -> Rect {
    runtime::table_content_area(Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    ))
}

fn help_keys(zh: bool) -> Vec<&'static str> {
    let mut keys = vec![
        if zh {
            "s  停止浏览器里的操作"
        } else {
            "s  Stop the browser's actions"
        },
        if zh {
            "点击 / 1–9  在浏览器里显示那个标签页"
        } else {
            "Click / 1–9  Show that tab in the browser"
        },
        if zh {
            "Backspace / ?  关闭帮助"
        } else {
            "Backspace / ?  Close help"
        },
    ];
    if runtime::quits_on_keys() {
        keys.push(if zh {
            "q / Ctrl+C  退出"
        } else {
            "q / Ctrl+C  Quit"
        });
    }
    keys
}

/// Draws the card as it stands at `now`, and returns the tabs it lists with their rows.
fn draw(
    frame: &mut Frame<'_>,
    browser: &Browser,
    view: &View,
    settings: &Settings,
    now: Instant,
) -> Vec<(u16, i64)> {
    let area = frame.area();
    let styles = settings.styles();
    let edge = styles.panel_base().patch(styles.border);
    frame.buffer_mut().set_style(area, styles.panel_base());
    frame.render_widget(
        Block::default().borders(Borders::ALL).border_style(edge),
        area,
    );
    if area.width < 3 || area.height < 3 {
        return Vec::new();
    }
    let inner = inner_area(area);
    let zh = settings.language == Language::ZhCn;
    let title_columns = runtime::frame_title_columns(&runtime::ViewState {
        frame_columns: area.width,
        ..Default::default()
    });
    let title = if view.help {
        String::from(if zh { "按键" } else { "Keys" })
    } else {
        title(browser, zh, title_columns, settings)
    };
    let title = truncate(&title, title_columns, settings.ambiguous_width);
    let connected = browser.is_connected();
    if !title.is_empty() {
        write_text(
            frame.buffer_mut(),
            area.x + 1,
            area.y,
            &format!(" {title} "),
            title_columns + 2,
            settings.ambiguous_width,
            edge,
        );
        // The dot takes the color of the session's tab group, so the card and the group match.
        if connected
            && !view.help
            && title.starts_with('●')
            && let Some(color) = browser.state().group_color.as_deref().and_then(group_color)
            && let Some(dot) = frame.buffer_mut().cell_mut((area.x + 2, area.y))
        {
            dot.set_fg(color);
        }
    }
    let keys = if !settings.key_hints {
        String::new()
    } else {
        let mut keys = Vec::new();
        if connected && !view.help {
            keys.push("s Stop");
        }
        keys.push("? Help");
        if runtime::quits_on_keys() {
            keys.push("q Quit");
        }
        keys.join("  ")
    };
    let lead = match (browser.notice(now), zh) {
        (Some(Notice::TabGone), true) => "这个标签页已关闭",
        (Some(Notice::TabGone), false) => "That tab is closed",
        (Some(Notice::TabNotShown), true) => "浏览器没有显示它",
        (Some(Notice::TabNotShown), false) => "The browser did not show it",
        (Some(Notice::StopSent), true) => "已请求停止",
        (Some(Notice::StopSent), false) => "Stop sent",
        // Which one it is matters once there are others, or when it is not in front of the user.
        (None, _) if connected && (browser.is_remote() || browser.browsers().len() > 1) => {
            browser.label().unwrap_or_default()
        }
        (None, _) => "",
    };
    runtime::draw_bottom_edge(
        frame,
        Rect::new(area.x, area.bottom() - 1, area.width, 1),
        lead,
        &EdgeLabels {
            keys,
            problem: None,
        },
        settings,
    );
    if view.help {
        frame.render_widget(
            Paragraph::new(help_keys(zh).join("\n"))
                .wrap(Wrap { trim: false })
                .style(styles.panel_base().patch(styles.text)),
            inner,
        );
        return Vec::new();
    }
    let mut lines = Lines {
        frame,
        area: inner,
        row: 0,
        settings,
        tab_rows: Vec::new(),
    };
    match browser.connection() {
        Connection::Waiting => {
            lines.paragraph(&waiting_text(browser, zh), styles.muted_text);
        }
        Connection::Connecting => lines.line(
            match (browser.is_opening_session(), zh) {
                (true, true) => "正在浏览器里打开本会话…",
                (true, false) => "Opening this session in the browser…",
                (false, true) => "正在等浏览器确认身份…",
                (false, false) => "Waiting for browser ID…",
            },
            styles.muted_text,
        ),
        Connection::Choose => lines.paragraph(&choose_text(browser, zh), styles.text),
        Connection::Lost => lines.paragraph(&lost_text(browser, zh), styles.error),
        Connection::Refused { message } => lines.paragraph(&message, styles.error),
        Connection::Connected { .. } => {
            let before: Vec<i64> = view.tab_rows.iter().map(|(_, tab)| *tab).collect();
            connected_lines(&mut lines, browser, &before, zh, now);
        }
    }
    lines.tab_rows
}

/// What the card says while the user has to choose a browser: those there are to choose from.
fn choose_text(browser: &Browser, zh: bool) -> String {
    let mut lines = vec![String::from(if zh {
        "请告诉 Agent 要用哪个浏览器："
    } else {
        "Tell the Agent which browser to use:"
    })];
    lines.extend(
        browser
            .browsers()
            .iter()
            .map(|browser| format!("• {}", browser.label)),
    );
    lines.join("\n")
}

/// What the card says once the browser in use went away.
fn lost_text(browser: &Browser, zh: bool) -> String {
    let label = browser.label().unwrap_or_default();
    let comeback = browser.comeback();
    let mut others = browser.other_browsers().len();
    if comeback == Comeback::OtherWay {
        others -= 1;
    }
    let mut lines = vec![match (comeback, zh) {
        (Comeback::Uncertain, true) => {
            format!("{label} 已断开。再连上时认不准是不是它，请告诉 Agent 重新选择浏览器。")
        }
        (Comeback::Uncertain, false) => format!(
            "{label} went away. It cannot be told for certain when it is back. Choose a browser again with the Agent."
        ),
        (Comeback::OtherWay, true) => {
            format!("{label} 已断开，但它还有另一种连接方式。要接着用它，告诉 Agent。")
        }
        (Comeback::OtherWay, false) => {
            format!(
                "{label} went away and is connected another way. Tell the Agent to go on there."
            )
        }
        (Comeback::ByItself, true) => format!("{label} 已断开。重新打开它，本会话会自动接上。"),
        (Comeback::ByItself, false) => {
            format!("{label} went away. Open it again and this session goes on in it.")
        }
    }];
    if others > 0 {
        lines.push(if zh {
            format!("另有 {others} 个浏览器连着；要换用，告诉 Agent。")
        } else {
            format!("Others connected: {others}. Tell the Agent to use one instead.")
        });
    }
    lines.extend(remote_absence_text(browser, zh).map(String::from));
    lines.join("\n")
}

/// What the card says of the browsers on other computers, while the Tick looks for one and the user
/// can do something about why there is none or has to know it.
fn remote_absence_text(browser: &Browser, zh: bool) -> Option<&'static str> {
    Some(match (browser.remote_absence()?, zh) {
        (Absence::Connecting | Absence::NotServed, _) => return None,
        (Absence::SignedOut, true) => "要用另一台电脑的浏览器，先用 /login 登录。",
        (Absence::SignedOut, false) => "For a browser on another computer, sign in with /login.",
        (Absence::SignInAgain, true) => "要用另一台电脑的浏览器，先用 /login 重新登录。",
        (Absence::SignInAgain, false) => {
            "For a browser on another computer, sign in again with /login."
        }
        (Absence::NotOffered, true) => "这个账号的服务不支持用另一台电脑的浏览器。",
        (Absence::NotOffered, false) => {
            "This account's service offers no browsers on other computers."
        }
        (Absence::TakenOver, true) => {
            "另一个 Tickloop 正在用其他电脑的浏览器；要在这里用，告诉 Agent。"
        }
        (Absence::TakenOver, false) => {
            "Another Tickloop uses the browsers on other computers. Tell the Agent to use them here."
        }
        (Absence::Unavailable, true) => "暂时连不上其他电脑的浏览器，会自动重试。",
        (Absence::Unavailable, false) => {
            "Browsers on other computers cannot be reached now; it is tried again by itself."
        }
        (Absence::Unchecked, true) => "要用另一台电脑的浏览器，关掉这个 Tick 再打开。",
        (Absence::Unchecked, false) => {
            "For a browser on another computer, close this Tick and open it again."
        }
    })
}

/// What the card says of an outdated extension, in [`OUTDATED_ROWS`] rows.
fn outdated_lines(version: &str, zh: bool) -> [String; OUTDATED_ROWS] {
    if zh {
        [
            format!("! 扩展版本 {version} 过旧"),
            "  到 chrome://extensions 更新".into(),
        ]
    } else {
        [
            format!("! Outdated extension {version}"),
            "  See chrome://extensions".into(),
        ]
    }
}

/// What a connected card lists, by what there is: the session's tabs, the current one marked, each
/// with its site; the steps left to the user; then an outdated extension. Every step gets a row,
/// then one tab, then the outdated extension; the rows left go to the other tabs, the last of them
/// saying how many more there are when they do not all fit. `before` are the tabs listed at the
/// last draw.
fn connected_lines(
    lines: &mut Lines<'_, '_>,
    browser: &Browser,
    before: &[i64],
    zh: bool,
    now: Instant,
) {
    let styles = lines.settings.styles();
    let state = browser.state();
    let tabs: Vec<&Tab> = state
        .tabs
        .iter()
        .filter(|tab| tab.active)
        .chain(state.tabs.iter().filter(|tab| !tab.active))
        .collect();
    let mut left = usize::from(lines.area.height);
    let mut take = |wanted: usize| {
        let taken = wanted.min(left);
        left -= taken;
        taken
    };
    let pending = take(state.pending.len());
    let wanted_tab_rows = tabs.len().max(1);
    let mut tab_rows = take(1);
    let outdated = browser
        .outdated_version()
        .map(|version| outdated_lines(version, zh));
    let outdated_rows = take(outdated.as_ref().map_or(0, |lines| lines.len()));
    tab_rows += take(wanted_tab_rows - tab_rows);
    let columns = usize::from(lines.area.width).saturating_sub(2);
    let is_marked = |tab: &Tab| browser.mark(tab.id, now).is_some();
    let (shown, more) = tabs_in_view(&tabs, tab_rows, before, is_marked);
    // An empty group says where pages will show, when a row is spare.
    let explain_empty = tabs.is_empty() && take(1) == 1;

    if tabs.is_empty() {
        if tab_rows > 0 {
            lines.line(
                if zh {
                    "分组里还没有标签页"
                } else {
                    "No tab in the group yet"
                },
                styles.muted_text,
            );
        }
        if explain_empty {
            lines.line(
                if zh {
                    "Agent 打开的网页会列在这里"
                } else {
                    "Pages the Agent opens show here"
                },
                styles.muted_text,
            );
        }
    }
    for tab in shown {
        let title = if tab.title.is_empty() {
            &tab.url
        } else {
            &tab.title
        };
        // The frame's title names the current tab's site already, so its own title comes first.
        let text = with_site(title, host(&tab.url), columns, !tab.active, lines.settings);
        let (text, style) = if tab.active {
            (format!("▸ {text}"), styles.strong)
        } else {
            (format!("  {text}"), styles.muted_text)
        };
        lines.tab(tab.id, &text, style, browser.mark(tab.id, now));
    }
    if more > 0 {
        lines.line(
            &if zh {
                format!("  另有 {more} 个标签页")
            } else {
                format!("  {more} more tabs")
            },
            styles.muted_text,
        );
    }
    for step in state.pending.iter().take(pending) {
        let label = if zh {
            "要你亲手做："
        } else {
            "Yours to do: "
        };
        lines.line(&format!("! {label}{}", step.summary), styles.error);
    }
    for line in outdated.iter().flatten().take(outdated_rows) {
        lines.line(line, styles.error);
    }
}

/// The tabs of `tabs` listed in `rows` rows, and how many more the last row counts when they do not
/// all fit. Those the Agent works in are listed first of all, then the current one, then those
/// listed `before`. A tab listed before stays on its row, so none moves under the user's pointer
/// while the Agent works; the others take the rows that are free, in the order of `tabs`.
fn tabs_in_view<'a>(
    tabs: &[&'a Tab],
    rows: usize,
    before: &[i64],
    is_marked: impl Fn(&Tab) -> bool,
) -> (Vec<&'a Tab>, usize) {
    let counts_the_rest = rows >= 2 && tabs.len() > rows;
    let places = tabs.len().min(rows - usize::from(counts_the_rest));
    let row_before = |tab: &Tab| before.iter().position(|id| *id == tab.id);
    let mut listed = tabs.to_vec();
    listed.sort_by_key(|tab| (!is_marked(tab), !tab.active, row_before(tab).is_none()));
    listed.truncate(places);

    let mut by_row: Vec<Option<&Tab>> = vec![None; places];
    let mut placed = Vec::new();
    for &tab in &listed {
        if let Some(row) = row_before(tab).filter(|row| *row < places) {
            by_row[row] = Some(tab);
            placed.push(tab.id);
        }
    }
    let mut others = tabs
        .iter()
        .copied()
        .filter(|tab| !placed.contains(&tab.id) && listed.iter().any(|listed| listed.id == tab.id));
    for row in by_row.iter_mut().filter(|row| row.is_none()) {
        *row = others.next();
    }
    let more = if counts_the_rest {
        tabs.len() - places
    } else {
        0
    };
    (by_row.into_iter().flatten().collect(), more)
}

/// The rows a connected card fills with everything in view, as [`connected_lines`] lays them out:
/// every step left to the user, every tab (or the line saying there is none and the one saying where
/// pages will show) and an outdated extension.
fn connected_rows(browser: &Browser) -> usize {
    let state = browser.state();
    let tabs = if state.tabs.is_empty() {
        2
    } else {
        state.tabs.len()
    };
    let outdated = browser.outdated_version().map_or(0, |_| OUTDATED_ROWS);
    state.pending.len() + tabs + outdated
}

/// `title`, then its site when both fit in `columns`. When they do not, the site goes, unless
/// `cut_title`, when the title is cut first and the site goes only when not even a short title would
/// fit beside it.
fn with_site(
    title: &str,
    host: &str,
    columns: usize,
    cut_title: bool,
    settings: &Settings,
) -> String {
    let site = host.strip_prefix("www.").unwrap_or(host);
    let joined = format!("{title} · {site}");
    if site.is_empty() || width(&joined, settings.ambiguous_width) <= columns {
        return if site.is_empty() {
            title.to_owned()
        } else {
            joined
        };
    }
    let room = columns.saturating_sub(width(site, settings.ambiguous_width) + 3);
    if !cut_title || room < 8 {
        return truncate(title, columns, settings.ambiguous_width);
    }
    format!(
        "{} · {site}",
        truncate(title, room, settings.ambiguous_width)
    )
}

/// The frame's title: where the browser stands and, once it is connected, the site of the tab the
/// Agent works in. Each falls back to a shorter form rather than be cut in `columns`.
fn title(browser: &Browser, zh: bool, columns: usize, settings: &Settings) -> String {
    let forms: Vec<String> = match (browser.connection(), zh) {
        (Connection::Waiting, true) => vec!["○ 等待浏览器连接".into(), "○ 等待".into()],
        (Connection::Waiting, false) => {
            vec!["○ Waiting for the browser".into(), "○ Waiting".into()]
        }
        (Connection::Connecting, true) => vec!["◌ 扩展正在连接".into(), "◌ 连接中".into()],
        (Connection::Connecting, false) => {
            vec!["◌ Extension connecting".into(), "◌ Connecting".into()]
        }
        (Connection::Choose, true) => vec!["○ 选择浏览器".into()],
        (Connection::Choose, false) => vec!["○ Choose a browser".into(), "○ Choose".into()],
        (Connection::Lost, true) => vec!["○ 浏览器已断开".into(), "○ 已断开".into()],
        (Connection::Lost, false) => vec!["○ The browser went away".into(), "○ Gone".into()],
        (Connection::Refused { .. }, true) => vec!["× 扩展未被接受".into(), "× 未接受".into()],
        (Connection::Refused { .. }, false) => {
            vec!["× Extension refused".into(), "× Refused".into()]
        }
        (Connection::Connected { .. }, _) => {
            let mut forms = Vec::new();
            let host = browser.state().active_tab().map(|tab| host(&tab.url));
            match browser.state().label.as_deref() {
                // The session's name as the browser shows it comes first, then the site.
                Some(label) => {
                    if let Some(host) = host {
                        forms.push(format!("● {label} · {host}"));
                        forms.push(format!("● {label} · {}", site(host)));
                    }
                    forms.push(format!("● {label}"));
                    let room = columns.saturating_sub(width("● ", settings.ambiguous_width));
                    if room > 1 {
                        forms.push(format!(
                            "● {}",
                            truncate(label, room, settings.ambiguous_width)
                        ));
                    }
                }
                None => {
                    if let Some(host) = host {
                        forms.push(format!("● {host}"));
                        forms.push(format!("● {}", site(host)));
                    }
                    forms.push(String::from(if zh {
                        "● 已连接"
                    } else {
                        "● Connected"
                    }));
                }
            }
            forms
        }
    };
    let mark = forms[0]
        .chars()
        .next()
        .map(String::from)
        .unwrap_or_default();
    forms
        .into_iter()
        .find(|form| width(form, settings.ambiguous_width) <= columns)
        .unwrap_or(mark)
}

/// The terminal color nearest to the color of Chrome's tab group `name`.
fn group_color(name: &str) -> Option<Color> {
    Some(match name {
        "grey" => Color::DarkGray,
        "blue" => Color::Blue,
        "red" => Color::Red,
        "yellow" => Color::Yellow,
        "green" => Color::Green,
        "pink" => Color::LightMagenta,
        "purple" => Color::Magenta,
        "cyan" => Color::Cyan,
        // Of the 16 colors, the nearest to Chrome's orange.
        "orange" => Color::LightRed,
        _ => return None,
    })
}

/// The last two labels of `host`, without its port: `shop.example.com` is `example.com`.
fn site(host: &str) -> &str {
    let name = host.split(':').next().unwrap_or(host);
    match name.rmatch_indices('.').nth(1) {
        Some((dot, _)) => &name[dot + 1..],
        None => name,
    }
}

/// What the card says while no browser is connected: what the user does, by how the registration
/// went, and where the extension is installed; then why none on another computer can be used, and
/// what opening the Tick wrote in the browsers' directories.
fn waiting_text(browser: &Browser, zh: bool) -> String {
    let setup = browser.setup();
    let browsers = |wanted: fn(&registration::Status) -> bool| {
        let names: Vec<_> = setup
            .registration
            .iter()
            .flatten()
            .filter(|entry| wanted(&entry.status))
            .map(|entry| entry.browser)
            .collect();
        names.join(if zh { "、" } else { ", " })
    };
    let written = browsers(|status| *status == registration::Status::Written);
    let replaced = browsers(|status| matches!(status, registration::Status::Replaced { .. }));
    let mut lines = vec![next_step(setup, zh), install(zh)];
    lines.extend(remote_absence_text(browser, zh).map(String::from));
    if !written.is_empty() {
        lines.push(if zh {
            format!("已为 {written} 登记原生消息主机。")
        } else {
            format!("Registered the host for {written}.")
        });
    }
    if !replaced.is_empty() {
        lines.push(if zh {
            format!("已把 {replaced} 的主机改指本程序。")
        } else {
            format!("Repointed {replaced}'s host here.")
        });
    }
    lines.join("\n")
}

/// Where the user installs the extension: the store page once it is published, or else how a
/// development build is loaded.
fn install(zh: bool) -> String {
    match (EXTENSION_STORE_URL, zh) {
        (Some(url), true) => format!("没装扩展？到这里安装：{url}"),
        (Some(url), false) => format!("No extension yet? Install it from {url}"),
        (None, true) => {
            "没装扩展？在 chrome://extensions 打开开发者模式，选「加载已解压的扩展程序」。".into()
        }
        (None, false) => {
            "No extension yet? Load it unpacked in chrome://extensions, in Developer mode.".into()
        }
    }
}

/// What the user does to connect the browser, by how the registration went.
fn next_step(setup: &Setup, zh: bool) -> String {
    let failed = match &setup.registration {
        Err(error) => Some(error.clone()),
        Ok(entries) => entries.iter().find_map(|entry| match &entry.status {
            registration::Status::Failed { error } => Some(format!("{}: {error}", entry.browser)),
            _ => None,
        }),
    };
    match (&setup.registration, failed, zh) {
        (_, Some(error), true) => format!("登记原生消息主机失败：{error}"),
        (_, Some(error), false) => format!("Registering the native messaging host failed: {error}"),
        (Ok(entries), None, true) if entries.is_empty() => {
            "没找到 Chrome、Chromium 或 Edge；装好一个并加上 Tickloop 扩展后再打开这个 Tick。".into()
        }
        (Ok(entries), None, false) if entries.is_empty() => {
            "No Chrome, Chromium or Edge found; install one with the Tickloop extension, then open this Tick again.".into()
        }
        (_, None, true) => "打开装了 Tickloop 扩展的浏览器，它会自己连上。".into(),
        (_, None, false) => "Open the browser with the Tickloop extension.".into(),
    }
}

/// The host of `url`, or `url` itself when it names none.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Writes the card's lines from the top, each cut to the width, until the rows run out.
struct Lines<'a, 'f> {
    frame: &'a mut Frame<'f>,
    area: Rect,
    row: u16,
    settings: &'a Settings,
    /// The tabs written so far, with their rows of the terminal.
    tab_rows: Vec<(u16, i64)>,
}

impl Lines<'_, '_> {
    fn line(&mut self, text: &str, style: Style) {
        if self.row >= self.area.height {
            return;
        }
        let columns = usize::from(self.area.width);
        let text = truncate(text, columns, self.settings.ambiguous_width);
        let base = self.settings.styles().panel_base();
        write_text(
            self.frame.buffer_mut(),
            self.area.x,
            self.area.y + self.row,
            &text,
            columns,
            self.settings.ambiguous_width,
            base.patch(style),
        );
        self.row += 1;
    }

    /// The row of the tab `id`, its whole width marked while the Agent works in it.
    fn tab(&mut self, id: i64, text: &str, style: Style, mark: Option<Mark>) {
        if self.row >= self.area.height {
            return;
        }
        let row = self.area.y + self.row;
        self.line(text, style);
        self.tab_rows.push((row, id));
        if let Some(mark) = mark {
            let background = match mark {
                Mark::Strong => WORK_STRONG,
                Mark::Soft => WORK_SOFT,
            };
            self.frame.buffer_mut().set_style(
                Rect::new(self.area.x, row, self.area.width, 1),
                Style::new().bg(background).fg(WORK_TEXT),
            );
        }
    }

    /// `text` wrapped over the rows left.
    fn paragraph(&mut self, text: &str, style: Style) {
        if self.row >= self.area.height {
            return;
        }
        let area = Rect {
            y: self.area.y + self.row,
            height: self.area.height - self.row,
            ..self.area
        };
        let base = self.settings.styles().panel_base();
        self.frame.render_widget(
            Paragraph::new(text.to_owned())
                .wrap(Wrap { trim: true })
                .style(base.patch(style)),
            area,
        );
        self.row = self.area.height;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::backend::TestBackend;
    use serde_json::{Value, json};
    use tick_sdk::stream::ToolRequest;
    use tokio::{sync::mpsc, time::Instant};

    use super::*;
    use crate::{
        EXTENSION_VERSION,
        catalog::Catalog,
        last_browser::LastBrowser,
        socket::Unreachable,
        tick::{LOCAL_JOIN_TIME, Session, Setup, Way},
    };

    /// The sizes every card is checked at: 30 by its minimum rows, 40 by its minimum and 40 by its
    /// maximum.
    const SIZES: [(u16, u16); 3] = [(30, 6), (40, 6), (40, crate::catalog::MAX_ROWS)];

    fn settings(focused: bool) -> Settings {
        Settings {
            language: Language::En,
            key_hints: focused,
            ..Settings::default()
        }
    }

    fn view(focused: bool) -> View {
        View {
            help: false,
            focused,
            told_rows: None,
            tab_rows: Vec::new(),
        }
    }

    /// Draws `browser`'s card now, and returns the tabs it lists with their rows.
    fn drawn(
        terminal: &mut Terminal<TestBackend>,
        browser: &Browser,
        focused: bool,
    ) -> Vec<(u16, i64)> {
        let mut tab_rows = Vec::new();
        terminal
            .draw(|frame| {
                tab_rows = draw(
                    frame,
                    browser,
                    &view(focused),
                    &settings(focused),
                    Instant::now(),
                );
            })
            .unwrap();
        tab_rows
    }

    fn screen(browser: &Browser, columns: u16, rows: u16, focused: bool) -> String {
        let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
        drawn(&mut terminal, browser, focused);
        let buffer = terminal.backend().buffer();
        (0..rows)
            .map(|row| {
                (0..columns)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn browser() -> Browser {
        Browser::new(
            Catalog::default(),
            Setup {
                session: Session::new(Some("hosted:4kqY8bXc2RnT0mWv7sLpQe"), None, 1),
                socket_directory: PathBuf::from("/tmp/s"),
                registration: Ok(vec![registration::Entry {
                    browser: "Google Chrome",
                    manifest: PathBuf::from("/m.json"),
                    status: registration::Status::Written,
                }]),
            },
            LastBrowser::default(),
        )
    }

    /// Connects `browser` to one called `name` on the socket numbered `slot`, by a connection that
    /// lasts as long as the test.
    fn connect(browser: &mut Browser, slot: usize, name: &str, now: Instant) {
        let (outbound, queued) = mpsc::unbounded_channel();
        std::mem::forget(queued);
        let generation = slot as u64;
        browser.link(Way::Local(slot), generation, outbound);
        let who = json!({
            "type": "browser", "id": format!("id-{name}"), "name": name, "product": "Chrome",
            "computer": "mini", "extension_version": EXTENSION_VERSION,
        });
        browser.receive(generation, &serde_json::to_vec(&who).unwrap(), now);
    }

    /// Lets the time pass in which other browsers can connect.
    fn settle(browser: &mut Browser) {
        let due = Instant::now() + std::time::Duration::from_secs(1);
        browser.expire(due);
    }

    /// A browser connected on a checkout page with something to do.
    fn connected(url: &str) -> Browser {
        let mut browser = browser();
        connect(&mut browser, 1, "Work", Instant::now());
        settle(&mut browser);
        let hello = json!({
            "type": "hello", "extension_version": EXTENSION_VERSION,
            "catalog": [{"name": "read_page", "description": "Read.", "input_schema": {"type": "object"}, "mutates": false}],
        });
        let update = json!({
            "type": "update",
            "state": {
                "tabs": [
                    {"id": 4, "title": "Checkout — Example Shop", "url": url, "active": true},
                    {"id": 5, "title": "Docs", "url": "https://docs.example.com/", "active": false}
                ],
                "pending": [{"id": "s1", "kind": "user_step", "summary": "Pay ¥299.00", "tab_id": 4}]
            }
        });
        let now = Instant::now();
        browser.receive(1, &serde_json::to_vec(&hello).unwrap(), now);
        browser.receive(1, &serde_json::to_vec(&update).unwrap(), now);
        browser
    }

    fn refused() -> Browser {
        let mut browser = browser();
        connect(&mut browser, 1, "Work", Instant::now());
        settle(&mut browser);
        browser.receive(
            1,
            br#"{"type":"refused","protocol":2,"code":"protocol","message":"the Tick speaks relay protocol 0 and this host speaks 2; update the one that is older"}"#,
            Instant::now(),
        );
        browser
    }

    fn connecting() -> Browser {
        let mut browser = browser();
        connect(&mut browser, 1, "Work", Instant::now());
        settle(&mut browser);
        browser
    }

    /// Checks the whole frame: every row as wide as the card, its corners, and `fields` shown.
    fn check(screen: &str, columns: u16, fields: &[&str]) {
        for line in screen.lines() {
            assert_eq!(
                tickloop_ui::format::width(line, Default::default()),
                usize::from(columns),
                "{screen}"
            );
        }
        assert!(screen.starts_with('┌') && screen.ends_with('┘'), "{screen}");
        for field in fields {
            assert!(screen.contains(field), "missing {field:?}:\n{screen}");
        }
    }

    #[test]
    fn every_state_is_laid_out_at_30_by_6_40_by_6_and_40_by_12() {
        let shop = "https://shop.example.com/checkout";
        for (columns, rows) in SIZES {
            let waiting = screen(&browser(), columns, rows, true);
            check(
                &waiting,
                columns,
                &[
                    "┌ ○ Waiting for the browser ",
                    "Open the browser with the",
                    "No extension yet? Load it",
                    "? Help",
                ],
            );
            assert!(!waiting.contains("s Stop"), "{waiting}");

            check(
                &screen(&connecting(), columns, rows, true),
                columns,
                &["┌ ◌ Extension connecting ", "Opening this session in"],
            );
            check(
                &screen(&refused(), columns, rows, true),
                columns,
                &["┌ × Extension refused ", "speaks 2;"],
            );

            // No row goes to a status: the tabs and what waits all show at 30×6.
            let card = screen(&connected(shop), columns, rows, true);
            check(
                &card,
                columns,
                &[
                    "┌ ● shop.example.com ",
                    "▸ Checkout — Example Shop",
                    "  Docs",
                    "! Yours to do: Pay ¥299.00",
                    "s Stop",
                ],
            );
            if columns == 40 {
                assert!(card.contains("  Docs · docs.example.com"), "{card}");
            }
        }
    }

    #[test]
    fn the_title_falls_back_to_a_shorter_form_rather_than_be_cut() {
        let long = "https://checkout.payments.eu-west.example.com/cart";
        let small = screen(&connected(long), 30, 6, true);
        assert!(small.starts_with("┌ ● example.com ─"), "{small}");
        let wide = screen(&connected(long), 60, 6, true);
        assert!(
            wide.starts_with("┌ ● checkout.payments.eu-west.example.com ─"),
            "{wide}"
        );
        let narrow = screen(&browser(), 20, 6, true);
        assert!(narrow.starts_with("┌ ○ Waiting ─"), "{narrow}");
        assert_eq!(site("localhost:8080"), "localhost");
        assert_eq!(site("a.b.example.co:443"), "example.co");
    }

    /// A browser connected on `url` that the extension names `label` with a tab group of `color`.
    fn labeled(url: &str, label: &str, color: &str) -> Browser {
        let mut browser = connected(url);
        let update = json!({
            "type": "update",
            "state": {
                "tabs": [{"id": 4, "title": "Checkout", "url": url, "active": true}],
                "label": label,
                "group_color": color,
            }
        });
        browser.receive(1, &serde_json::to_vec(&update).unwrap(), Instant::now());
        browser
    }

    #[test]
    fn the_title_names_the_session_as_the_browser_does_with_a_dot_of_its_groups_color() {
        let shop = "https://shop.example.com/checkout";
        let wide = screen(&labeled(shop, "ticks · 9897", "purple"), 60, 6, true);
        assert!(
            wide.starts_with("┌ ● ticks · 9897 · shop.example.com ─"),
            "{wide}"
        );
        // Short of room the site goes first, then the name is cut.
        let small = screen(&labeled(shop, "ticks · 9897", "purple"), 30, 6, true);
        assert!(small.starts_with("┌ ● ticks · 9897 ─"), "{small}");
        let long = "Fix the redirect after signing in on the login…";
        let small = screen(&labeled(shop, long, "purple"), 30, 6, true);
        assert!(small.starts_with("┌ ● Fix the redirect"), "{small}");
        check(&small, 30, &["…"]);

        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        for (color, expected) in [
            ("purple", Color::Magenta),
            ("orange", Color::LightRed),
            ("grey", Color::DarkGray),
        ] {
            let browser = labeled(shop, "ticks", color);
            drawn(&mut terminal, &browser, true);
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(2, 0)].symbol(), "●");
            assert_eq!(buffer[(2, 0)].fg, expected, "{color}");
            // Only the dot: the name keeps the frame's color.
            assert_ne!(buffer[(4, 0)].fg, expected, "{color}");
        }
        // Without a name the title is as before, its dot in the frame's color.
        let browser = connected(shop);
        drawn(&mut terminal, &browser, true);
        assert!(screen(&browser, 40, 6, true).starts_with("┌ ● shop.example.com ─"));
        assert_eq!(
            terminal.backend().buffer()[(2, 0)].fg,
            terminal.backend().buffer()[(4, 0)].fg
        );
    }

    #[test]
    fn a_looked_at_card_shows_no_keys_and_entering_it_moves_nothing() {
        for browser in [browser(), connected("https://shop.example.com/")] {
            for (columns, rows) in SIZES {
                let entered = screen(&browser, columns, rows, true);
                let looked_at = screen(&browser, columns, rows, false);
                assert!(!looked_at.contains("Help"), "{looked_at}");
                assert!(!looked_at.contains("Stop"), "{looked_at}");
                assert!(entered.contains("? Help"), "{entered}");
                // Everything above the bottom edge stays where it is.
                let content = |screen: &str| {
                    let lines: Vec<_> = screen.lines().collect();
                    lines[..lines.len() - 1].join("\n")
                };
                assert_eq!(content(&entered), content(&looked_at));
            }
        }
    }

    #[test]
    fn switching_the_focus_back_and_forth_leaves_nothing_stale() {
        let browser = connected("https://shop.example.com/");
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        for focused in [true, false, true, false] {
            drawn(&mut terminal, &browser, focused);
            let shown: String = {
                let buffer = terminal.backend().buffer();
                (0..6)
                    .map(|row| {
                        (0..40)
                            .map(|column| buffer[(column, row)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            assert_eq!(shown, screen(&browser, 40, 6, focused));
        }
    }

    /// A browser connected with `tabs` and `pending`.
    fn with(tabs: Value, pending: Value) -> Browser {
        let mut browser = browser();
        connect(&mut browser, 1, "Work", Instant::now());
        settle(&mut browser);
        let now = Instant::now();
        let hello = json!({
            "type": "hello", "extension_version": EXTENSION_VERSION,
            "catalog": [{"name": "read_page", "description": "Read.", "input_schema": {"type": "object"}, "mutates": false}],
        });
        browser.receive(1, &serde_json::to_vec(&hello).unwrap(), now);
        let update = json!({"type": "update", "state": {"tabs": tabs, "pending": pending}});
        browser.receive(1, &serde_json::to_vec(&update).unwrap(), now);
        browser
    }

    /// Twelve tabs, the sixth the current one.
    fn many_tabs() -> Value {
        (0..12)
            .map(|id| json!({"id": id, "title": format!("Page {id}"), "url": format!("https://www.site{id}.example/x"), "active": id == 5}))
            .collect()
    }

    /// The Agent begins reading the tab `tab`.
    fn read(browser: &mut Browser, tab: i64, now: Instant) {
        let request = ToolRequest {
            id: json!(tab),
            tool: "read_page".into(),
            args: json!({"tab_id": tab}),
        };
        assert!(browser.call(request, now).is_none());
    }

    #[test]
    fn a_connected_card_lists_its_tabs_and_what_waits_and_no_calls() {
        // As in the card that was reported: connected, no tab yet.
        let empty = screen(&with(json!([]), json!([])), 40, 8, true);
        check(
            &empty,
            40,
            &["No tab in the group yet", "Pages the Agent opens show here"],
        );

        let pending =
            json!([{"id": "s1", "kind": "user_step", "summary": "Enter the code", "tab_id": 5}]);
        let mut busy = with(many_tabs(), pending);
        read(&mut busy, 5, Instant::now());
        let tall = screen(&busy, 40, 8, true);
        check(
            &tall,
            40,
            &[
                "▸ Page 5 · site5.example",
                "  Page 2 · site2.example",
                "  8 more tabs",
                "! Yours to do: Enter the code",
            ],
        );
        assert!(!tall.contains("read_page"), "{tall}");
        let first_tab = tall.find("▸ Page 5").unwrap();
        assert!(first_tab < tall.find("8 more tabs").unwrap(), "{tall}");
        // Short of rows, the tabs give way first: what waits stays.
        let small = screen(&busy, 30, 6, true);
        check(
            &small,
            30,
            &[
                "▸ Page 5 · site5.example",
                "  10 more tabs",
                "! Yours to do: Enter the",
            ],
        );
    }

    #[test]
    fn the_rows_of_the_tabs_worked_in_are_marked_and_no_others() {
        let mut browser = with(many_tabs(), json!([]));
        let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
        let marked = |terminal: &Terminal<TestBackend>, rows: &[(u16, i64)]| -> Vec<i64> {
            let buffer = terminal.backend().buffer();
            rows.iter()
                .filter(|(row, _)| {
                    // The whole row between the edges, in a colour its text reads on.
                    let inner = inner_area(Rect::new(0, 0, 40, 14));
                    let filled = (inner.x..inner.right()).filter(|&column| {
                        let cell = &buffer[(column, *row)];
                        [WORK_STRONG, WORK_SOFT].contains(&cell.bg) && cell.fg == WORK_TEXT
                    });
                    let filled = filled.count();
                    assert!(filled == 0 || filled == usize::from(inner.width));
                    filled > 0
                })
                .map(|(_, tab)| *tab)
                .collect()
        };
        let rows = drawn(&mut terminal, &browser, true);
        assert_eq!(rows.len(), 12);
        assert_eq!(rows[0], (1, 5));
        assert!(marked(&terminal, &rows).is_empty());

        let now = Instant::now();
        read(&mut browser, 5, now);
        read(&mut browser, 9, now);
        let rows = drawn(&mut terminal, &browser, true);
        assert_eq!(marked(&terminal, &rows), [5, 9]);
    }

    /// Draws the card of `browser` as `view` stands, and returns the tabs it lists from the top.
    fn listed(browser: &Browser, view: &mut View, rows: u16) -> Vec<i64> {
        let mut terminal = Terminal::new(TestBackend::new(40, rows)).unwrap();
        render(
            &mut terminal,
            browser,
            view,
            &settings(true),
            Instant::now(),
        )
        .unwrap();
        view.tab_rows.iter().map(|(_, tab)| *tab).collect()
    }

    #[test]
    fn a_folded_tab_is_brought_into_view_while_it_is_worked_in_and_no_other_row_moves() {
        let mut browser = with(many_tabs(), json!([]));
        let mut view = view(true);
        assert_eq!(listed(&browser, &mut view, 6), [5, 0, 1]);
        read(&mut browser, 9, Instant::now());
        assert_eq!(listed(&browser, &mut view, 6), [5, 0, 9]);
        check(&screen(&browser, 40, 6, true), 40, &["  9 more tabs"]);
        // With more at work than rows, the current tab gives way last, and 9 stays where it is.
        for tab in [7, 8] {
            read(&mut browser, tab, Instant::now());
        }
        assert_eq!(listed(&browser, &mut view, 6), [7, 8, 9]);
        // When the work ends, the rows stay but for the current tab, which takes one.
        browser.stop(Instant::now());
        assert_eq!(listed(&browser, &mut view, 6), [7, 8, 5]);

        // One that is in view already changes nothing.
        let mut browser = with(many_tabs(), json!([]));
        let mut view = self::view(true);
        assert_eq!(listed(&browser, &mut view, 6), [5, 0, 1]);
        read(&mut browser, 0, Instant::now());
        assert_eq!(listed(&browser, &mut view, 6), [5, 0, 1]);
    }

    #[test]
    fn the_rows_stay_when_the_agent_turns_to_another_tab_and_when_one_closes() {
        let tabs = |ids: &[i64], active: i64| -> Value {
            ids.iter()
                .map(|id| json!({"id": id, "title": format!("Page {id}"), "url": "https://a.example/", "active": *id == active}))
                .collect()
        };
        let mut browser = with(tabs(&[1, 2, 3, 4], 1), json!([]));
        let mut view = view(true);
        assert_eq!(listed(&browser, &mut view, 8), [1, 2, 3, 4]);
        let update = |browser: &mut Browser, tabs: Value| {
            let update = json!({"type": "update", "state": {"tabs": tabs}});
            browser.receive(1, &serde_json::to_vec(&update).unwrap(), Instant::now());
        };
        update(&mut browser, tabs(&[1, 2, 3, 4], 3));
        assert_eq!(listed(&browser, &mut view, 8), [1, 2, 3, 4]);
        // A new tab takes the row of the one that closed.
        update(&mut browser, tabs(&[1, 3, 4, 5], 5));
        assert_eq!(listed(&browser, &mut view, 8), [1, 5, 3, 4]);
    }

    #[test]
    fn a_card_with_several_browsers_lists_them_to_choose_from_and_names_the_one_in_use() {
        let now = Instant::now();
        let mut browser = browser();
        connect(&mut browser, 1, "Work", now);
        connect(&mut browser, 2, "Home", now);
        settle(&mut browser);
        check(
            &screen(&browser, 40, 8, true),
            40,
            &[
                "┌ ○ Choose a browser ",
                "Tell the Agent which browser to use:",
                "• mini · Chrome · Work",
                "• mini · Chrome · Home",
            ],
        );

        // One alone is not named: there is nothing to tell it from.
        let mut browser = with(json!([]), json!([]));
        assert!(!screen(&browser, 60, 8, true).contains("mini · Chrome"));
        connect(&mut browser, 2, "Home", now);
        check(
            &screen(&browser, 60, 8, true),
            60,
            &[" mini · Chrome · Work "],
        );
        // Once it goes, the card says so and does not turn to the other one.
        browser.unlink(1, now);
        check(
            &screen(&browser, 40, 8, true),
            40,
            &[
                "┌ ○ The browser went away ",
                "mini · Chrome · Work went away.",
                "Others connected: 1.",
            ],
        );
    }

    /// The Daemon's list of the browsers on other computers, heard on a connection of its own.
    fn hear_list(browser: &mut Browser, list: &Value) {
        const LIST: u64 = 100;
        browser.link_list(LIST, mpsc::unbounded_channel().0);
        browser.receive(LIST, &serde_json::to_vec(list).unwrap(), Instant::now());
    }

    #[test]
    fn a_browser_that_went_and_is_there_another_way_is_said_to_be_chosen_again() {
        let now = Instant::now();
        let mut browser = with(json!([]), json!([]));
        let work = json!({"id": "id-Work", "name": "Work", "product": "Chrome", "computer": "mini", "extension_version": EXTENSION_VERSION});
        hear_list(
            &mut browser,
            &json!({"type": "browsers", "browsers": [work]}),
        );
        browser.unlink(1, now);
        let (zh, en) = (lost_text(&browser, true), lost_text(&browser, false));
        assert!(
            zh.contains("另一种连接方式") && !zh.contains("自动接上"),
            "{zh}"
        );
        assert!(en.contains("connected another way"), "{en}");
        // It is not one of the others.
        assert!(!en.contains("Others connected"), "{en}");
    }

    #[test]
    fn a_silent_host_is_still_identifying_its_browser() {
        let mut browser = browser();
        let (outbound, _queued) = mpsc::unbounded_channel();
        browser.link(Way::Local(1), 1, outbound);
        check(
            &screen(&browser, 30, 6, true),
            30,
            &["Waiting for browser ID"],
        );
    }

    #[test]
    fn a_waiting_card_says_why_no_browser_on_another_computer_can_be_used() {
        for (reason, zh, en) in [
            ("signed_out", "先用 /login 登录", "sign in with /login"),
            (
                "sign_in_again",
                "/login 重新登录",
                "sign in again with /login",
            ),
            ("not_offered", "不支持", "offers no browsers"),
            (
                "taken_over",
                "告诉 Agent",
                "Tell the Agent to use them here",
            ),
            ("unavailable", "自动重试", "tried again by itself"),
        ] {
            let mut browser = browser();
            hear_list(
                &mut browser,
                &json!({"type": "browsers", "reason": reason, "browsers": []}),
            );
            assert!(waiting_text(&browser, true).contains(zh), "{reason}");
            assert!(waiting_text(&browser, false).contains(en), "{reason}");
            // With a browser on this computer the card says nothing of it.
            connect(&mut browser, 1, "Work", Instant::now());
            assert_eq!(remote_absence_text(&browser, false), None, "{reason}");
        }
        let mut browser = browser();
        hear_list(
            &mut browser,
            &json!({"type": "browsers", "reason": "connecting", "browsers": []}),
        );
        assert_eq!(remote_absence_text(&browser, false), None);
    }

    #[test]
    fn a_browser_on_another_computer_is_named_on_the_card_also_when_it_is_the_only_one() {
        const DESK: u64 = 7;
        let now = Instant::now();
        let mut browser = browser();
        let desk = json!({"id": "desk", "name": "Work", "product": "Chrome", "computer": "studio", "extension_version": EXTENSION_VERSION});
        hear_list(
            &mut browser,
            &json!({"type": "browsers", "account": {"id": "u_1", "name": "Ada"}, "browsers": [desk]}),
        );
        browser.expire(Instant::now() + LOCAL_JOIN_TIME);
        let (outbound, _queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote("desk".into()), DESK, outbound);
        for message in [
            json!({"type": "browser", "id": "desk", "name": "Work", "product": "Chrome", "computer": "studio", "extension_version": EXTENSION_VERSION}),
            json!({"type": "hello", "extension_version": EXTENSION_VERSION, "catalog": []}),
        ] {
            browser.receive(DESK, &serde_json::to_vec(&message).unwrap(), now);
        }
        check(
            &screen(&browser, 60, 8, true),
            60,
            &["┌ ● Connected ", " studio · Chrome · Work "],
        );
        // A stop is said in place of the name only for a moment.
        browser.stop(now);
        let at = |browser: &Browser, now: Instant| {
            let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
            terminal
                .draw(|frame| {
                    draw(frame, browser, &view(true), &settings(true), now);
                })
                .unwrap();
            terminal.backend().to_string()
        };
        assert!(at(&browser, now).contains("Stop sent"));
        let later = at(&browser, now + std::time::Duration::from_secs(60));
        assert!(later.contains("studio · Chrome · Work"), "{later}");
        assert!(!later.contains("Stop sent"), "{later}");
        // The list still has it for a moment, and it is not one of the others.
        browser.unlink(DESK, now);
        let lost = screen(&browser, 40, 8, true);
        check(&lost, 40, &["studio · Chrome · Work went away."]);
        assert!(!lost.contains("Others connected"), "{lost}");
    }

    #[test]
    fn a_host_this_tick_does_not_know_is_told_from_a_missing_extension() {
        let mut browser = browser();
        let reason = "the browser still runs an earlier tick-browser. Reload the Tickloop extension or restart the browser, once";
        browser.unreachable(
            &Way::Local(1),
            Unreachable::Refused(reason.into()),
            Instant::now(),
        );
        let shown = screen(&browser, 40, 8, true);
        check(
            &shown,
            40,
            &["┌ × Extension refused ", "Reload the", "once"],
        );
        assert!(!shown.contains("No extension"), "{shown}");
    }

    #[test]
    fn an_outdated_extension_is_named_with_where_to_update_it_and_goes_on_working() {
        let mut browser = with(json!([]), json!([]));
        assert!(!screen(&browser, 40, 8, true).contains("chrome://extensions"));
        let hello = json!({"type": "hello", "extension_version": "0.1.0", "catalog": []});
        browser.receive(1, &serde_json::to_vec(&hello).unwrap(), Instant::now());
        for columns in [30, 40] {
            check(
                &screen(&browser, columns, 6, true),
                columns,
                &[
                    "No tab in the group yet",
                    "! Outdated extension 0.1.0",
                    "  See chrome://extensions",
                ],
            );
        }
        assert!(browser.is_connected());
    }

    #[test]
    fn a_click_finds_the_tab_on_its_row_and_nothing_elsewhere() {
        let browser = connected("https://shop.example.com/");
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        let mut view = view(true);
        render(
            &mut terminal,
            &browser,
            &mut view,
            &settings(true),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(view.tab_rows, [(1, 4), (2, 5)]);
        assert_eq!(view.tab_at(2), Some(5));
        // The frame and the row of what waits are no tab's.
        assert_eq!(view.tab_at(0), None);
        assert_eq!(view.tab_at(3), None);
        assert_eq!(view.nth_tab(0), Some(4));
        assert_eq!(view.nth_tab(2), None);
        // The help lists no tab.
        view.help = true;
        render(
            &mut terminal,
            &browser,
            &mut view,
            &settings(true),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(view.tab_at(1), None);
    }

    #[test]
    fn the_card_says_when_the_tab_the_user_asked_to_see_is_gone() {
        let mut browser = connected("https://shop.example.com/");
        let now = Instant::now();
        browser.show_tab(5, now);
        let update = json!({"type": "update", "state": {"tabs": [
            {"id": 4, "title": "Checkout", "url": "https://shop.example.com/", "active": true}
        ]}});
        browser.receive(1, &serde_json::to_vec(&update).unwrap(), now);
        check(
            &screen(&browser, 40, 6, true),
            40,
            &[" That tab is closed ", "▸ Checkout"],
        );
    }

    #[test]
    fn a_card_dragged_down_to_30_by_6_is_laid_out_afresh_at_every_size() {
        let browser = connected("https://shop.example.com/");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let sizes = (0..=24u16).map(|step| (80 - step * 50 / 24, 24 - step * 18 / 24));
        for (columns, rows) in sizes {
            terminal.backend_mut().resize(columns, rows);
            terminal.resize(Rect::new(0, 0, columns, rows)).unwrap();
            drawn(&mut terminal, &browser, true);
            let buffer = terminal.backend().buffer();
            let shown = (0..rows)
                .map(|row| {
                    (0..columns)
                        .map(|column| buffer[(column, row)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                shown,
                screen(&browser, columns, rows, true),
                "{columns}×{rows}"
            );
        }
        let small = screen(&browser, 30, 6, true);
        check(&small, 30, &["! Yours to do", "? Help"]);
    }

    /// The rows of `screen` between its top and bottom edges, with the empty ones at the end left
    /// out.
    fn content_rows(screen: &str) -> Vec<String> {
        let lines: Vec<&str> = screen.lines().collect();
        let mut content: Vec<String> = lines[1..lines.len() - 1]
            .iter()
            .map(|line| line.trim_matches(|c: char| c == '│' || c == ' ').to_owned())
            .collect();
        while content.last().is_some_and(String::is_empty) {
            content.pop();
        }
        content
    }

    #[test]
    fn the_rows_a_card_wants_are_the_rows_its_content_fills() {
        let tabs: Vec<Value> = (0..4)
            .map(|id| json!({"id": id, "title": format!("Page {id}"), "url": format!("https://site{id}.example/"), "active": id == 0}))
            .collect();
        let cards = [
            browser(),
            connecting(),
            refused(),
            with(json!([]), json!([])),
            connected("https://shop.example.com/checkout"),
            with(
                json!(tabs),
                json!([{"id": "s1", "kind": "user_step", "summary": "Sign in", "tab_id": 0}]),
            ),
        ];
        for browser in &cards {
            for columns in [30, 40, 50] {
                let wanted = wanted_rows(browser, &view(true), &settings(true), columns);
                // At the rows it wants, the card shows everything it would with rows to spare,
                // and fills them all.
                let fitting = content_rows(&screen(browser, columns, wanted, true));
                let roomy = content_rows(&screen(browser, columns, wanted + 4, true));
                assert_eq!(fitting, roomy, "{columns} columns");
                assert_eq!(fitting.len(), usize::from(wanted - 2), "{columns} columns");
            }
        }
        // Connected without a tab: the two lines on the tabs.
        let rows = |browser: &Browser, columns| {
            wanted_rows(browser, &view(true), &settings(true), columns)
        };
        assert_eq!(rows(&cards[3], 40), 2 + 2);
        // Four tabs and a step left to the user.
        assert_eq!(rows(&cards[5], 40), 2 + 4 + 1);
        // The help lists its keys, whatever the card shows behind it.
        let help = View {
            help: true,
            ..view(true)
        };
        assert_eq!(
            usize::from(wanted_rows(&cards[5], &help, &settings(true), 50)),
            2 + help_keys(false).len()
        );
        // Twelve tabs want more rows than the card declares; the host keeps it at its maximum.
        let many: Vec<Value> = (0..12)
            .map(|id| json!({"id": id, "title": format!("Page {id}"), "url": "https://a.example/", "active": id == 0}))
            .collect();
        assert!(rows(&with(json!(many), json!([])), 40) > crate::catalog::MAX_ROWS);
        assert_eq!(
            tick_market::viewport::wanted_rows(9),
            "\x1b]7777;tickloop;rows=9\x07"
        );
    }

    #[test]
    fn rendering_tells_the_host_the_rows_only_when_they_change() {
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        let mut view = view(true);
        let empty = with(json!([]), json!([]));
        render(
            &mut terminal,
            &empty,
            &mut view,
            &settings(true),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(view.told_rows, Some(2 + 2));
        let tabs: Vec<Value> = (0..6)
            .map(|id| json!({"id": id, "title": format!("Page {id}"), "url": "https://a.example/", "active": id == 0}))
            .collect();
        let busy = with(json!(tabs), json!([]));
        render(
            &mut terminal,
            &busy,
            &mut view,
            &settings(true),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(
            view.told_rows,
            Some(2 + 6),
            "whatever rows the terminal has now"
        );
        render(
            &mut terminal,
            &empty,
            &mut view,
            &settings(true),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(view.told_rows, Some(2 + 2), "and back");
    }

    #[test]
    fn a_waiting_card_says_what_opening_the_tick_wrote_and_how_to_connect() {
        let mut browser = browser();
        let tall = screen(&browser, 40, 8, false);
        assert!(
            tall.contains("Registered the host for Google Chrome."),
            "{tall}"
        );
        assert!(
            tall.contains("Open the browser with the Tickloop"),
            "{tall}"
        );
        // Until the store page exists, the development build's way to install.
        assert!(
            tall.contains("No extension yet? Load it unpacked in")
                && tall.contains("chrome://extensions"),
            "{tall}"
        );

        browser = Browser::new(
            Catalog::default(),
            Setup {
                session: Session::new(Some("hosted:4kqY8bXc2RnT0mWv7sLpQe"), None, 1),
                socket_directory: PathBuf::from("/tmp/s"),
                registration: Ok(vec![
                    registration::Entry {
                        browser: "Google Chrome",
                        manifest: PathBuf::from("/c.json"),
                        status: registration::Status::Current,
                    },
                    registration::Entry {
                        browser: "Microsoft Edge",
                        manifest: PathBuf::from("/e.json"),
                        status: registration::Status::Replaced {
                            previous_path: Some("/other/tick-browser".into()),
                        },
                    },
                ]),
            },
            LastBrowser::default(),
        );
        let tall = screen(&browser, 40, 8, false);
        assert!(
            tall.contains("Repointed Microsoft Edge's host here."),
            "{tall}"
        );
        assert!(!tall.contains("Registered"), "{tall}");
        assert_eq!(
            waiting_text(&browser, true),
            "打开装了 Tickloop 扩展的浏览器，它会自己连上。\n没装扩展？在 chrome://extensions 打开开发者模式，选「加载已解压的扩展程序」。\n已把 Microsoft Edge 的主机改指本程序。"
        );
    }

    #[test]
    fn hosts_come_from_urls() {
        assert_eq!(
            host("https://shop.example.com/cart?x=1"),
            "shop.example.com"
        );
        assert_eq!(host("about:blank"), "about:blank");
        assert_eq!(host("http://localhost:8080#top"), "localhost:8080");
    }
}
