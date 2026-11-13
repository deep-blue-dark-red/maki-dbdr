use std::borrow::Cow;
use std::collections::VecDeque;
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{RetryInfo, Status};

use crate::theme;

use maki_providers::format_tokens;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::repaint::{Cadence, Dirty};

const FAST_LABEL: &str = " [fast]";
const WORKFLOW_LABEL: &str = " [workflow]";
const RESTRICTED_LABEL: &str = " [restricted]";
const YOLO_LABEL: &str = " [yolo]";
const YOLO_DIM_FACTOR: f32 = 0.15;

pub struct UsageStats {
    /// The whole session's bill, drawn next to the focused chat's own once
    /// subagents make the two differ.
    pub global_cost: Option<f64>,
    pub context_size: u32,
    pub cost: Option<f64>,
    /// What this chat's turns would have cost at the provider's published list
    /// price, shown next to `cost` only when the model is subsidised.
    pub list_cost: Option<f64>,
    /// Name of the subscription covering the bill (e.g. `"Max"`). `None`
    /// on every non-subsidised model, which keeps the list-price figure hidden.
    pub subsidy_source: Option<Arc<str>>,
    pub context_window: u32,
    pub show_global: bool,
}

#[derive(Clone)]
pub struct StreamingInfo {
    pub duration: Duration,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub active_tools: Vec<String>,
    /// Whether a tool call is currently executing (as opposed to waiting on
    /// the API for the next response). Shown as `Working`, distinct from
    /// `Waiting` for the no-text-yet, no-tool-running case.
    pub tool_active: bool,
}

pub struct TurnStats {
    pub pp_tps: f64,
    pub tg_tps: f64,
    /// Thinking tokens the last round billed, a subset of its output tokens.
    /// Zero when the provider doesn't report them (Anthropic folds thinking
    /// into `output_tokens`), which hides the field rather than showing "0".
    pub thinking_tokens: u32,
    /// Cumulative cache hit rate across the session.
    pub cache_rate: f64,
    /// Whether the most recent turn was a cache miss (cache_read == 0).
    pub last_turn_cache_miss: bool,
    /// Cumulative cost paid for the cached portion of the context (cache_read tokens).
    pub cache_hit_cost: f64,
    /// Cost to re-send the current context uncached (full input at input rate).
    pub cache_miss_cost: f64,
    /// Share of output tokens reuse avoided, `None` until there is reuse.
    /// Appended as `P {:.1}%`.
    pub reuse_pct: Option<f64>,
}

pub struct StatusBarContext<'a> {
    pub status: &'a Status,
    pub mode_label: Cow<'static, str>,
    pub mode_style: Style,
    pub model_id: &'a str,
    pub stats: UsageStats,
    pub auto_scroll: bool,
    pub chat_name: Option<&'a str>,
    pub session_name: Option<&'a str>,
    pub retry_info: Option<&'a RetryInfo>,
    pub thinking_label: Option<Cow<'static, str>>,
    pub fast: bool,
    pub workflow: bool,
    /// The folder has a trust question nobody answered with a yes. Sourced from
    /// the question, not from `!is_trusted()`, which is true in every folder
    /// with no `.maki` at all.
    pub restricted: bool,
    pub yolo: bool,
    pub restoring: bool,
    pub streaming_info: Option<StreamingInfo>,
    pub streaming_active: bool,
    pub verbose: bool,
    pub last_turn_stats: Option<&'a TurnStats>,
    pub show_token_stats: bool,
    /// Warning shown when idle >5 min with a large context (cache likely dropped):
    /// an estimate of the extra cost to re-send the context uncached.
    pub cache_miss_warning: Option<String>,
}

pub struct StatusBar {
    flash: Option<(String, Style, Instant)>,
    /// Messages waiting for the line, oldest first.
    queued: VecDeque<String>,
    cwd_branch: String,
    pub flash_duration: Duration,
    branch_update_rx: Option<flume::Receiver<()>>,
}

impl StatusBar {
    pub fn new(flash_duration: Duration) -> Self {
        Self {
            flash: None,
            queued: VecDeque::new(),
            cwd_branch: cwd_branch_label(),
            flash_duration,
            branch_update_rx: spawn_branch_watcher(),
        }
    }

    /// Shows {msg} now, replacing whatever was showing. It answers something
    /// the user just did, and they want the latest state, not the one before.
    pub fn flash(&mut self, msg: String) {
        self.flash_styled(msg, theme::current().status_notice);
    }

    /// [`Self::flash`] for messages whose meaning rides on a color, such as
    /// the green cache keep-alive ping.
    pub fn flash_styled(&mut self, msg: String, style: Style) {
        tracing::info!(msg = %msg, "status flash");
        self.flash = Some((msg, style, Instant::now()));
    }

    /// Shows {msg} once the line is free, behind anything already waiting.
    /// Startup warnings come in a batch, and [`Self::flash`] would keep only
    /// the last of them.
    pub fn queue_flash(&mut self, msg: String) {
        if self.flash.is_some() {
            self.queued.push_back(msg);
            return;
        }
        self.flash(msg);
    }

    #[cfg(test)]
    pub fn flash_text(&self) -> Option<&str> {
        self.flash.as_ref().map(|(s, _, _)| s.as_str())
    }

    pub fn refresh_cwd(&mut self) {
        self.cwd_branch = cwd_branch_label();
    }

    pub fn poll_branch_update(&mut self) -> Dirty {
        let Some(rx) = &self.branch_update_rx else {
            return Dirty::NO;
        };
        if rx.try_iter().next().is_none() {
            return Dirty::NO;
        }
        let branch = cwd_branch_label();
        let changed = branch != self.cwd_branch;
        self.cwd_branch = branch;
        Dirty::from(changed)
    }

    /// Takes down what is showing and hands the line to the next waiting
    /// message. The queue is kept on purpose: a turn ending makes a hint like
    /// "press esc again" stale, but not a startup warning nobody read yet.
    pub fn clear_flash(&mut self) {
        self.show_next();
    }

    pub fn clear_expired_hint(&mut self) -> Dirty {
        if self
            .flash
            .as_ref()
            .is_none_or(|(_, _, t)| t.elapsed() < self.flash_duration)
        {
            return Dirty::NO;
        }
        self.show_next();
        Dirty::YES
    }

    /// The one way a message leaves the line, so none can leave it without
    /// handing it to the next.
    fn show_next(&mut self) {
        self.flash = self
            .queued
            .pop_front()
            .map(|msg| (msg, theme::current().status_notice, Instant::now()));
    }

    /// The bar spins for a whole turn, again while a restore is in flight, and
    /// it counts a retry down by the second. It sits next to [`Self::view`] so
    /// a new moving span cannot forget to claim its frames.
    ///
    /// A queue claims frames too. Startup fills it and then the UI sits idle,
    /// so without frames the next message would never get its turn.
    pub fn cadence(&self, status: &Status, restoring: bool, retrying: bool) -> Cadence {
        Cadence::when(
            *status == Status::Streaming || restoring || retrying || !self.queued.is_empty(),
            Cadence::SPINNER,
        )
    }

    pub fn view(&self, frame: &mut Frame, area: Rect, ctx: &StatusBarContext) {
        let mut left_spans = Vec::new();

        if let Some(info) = &ctx.streaming_info {
            let info_style = if ctx.streaming_active {
                theme::current().spinner
            } else {
                theme::current().status_dim
            };
            if !info.active_tools.is_empty() {
                let tool_list = info.active_tools.join(", ");
                let duration_secs = info.duration.as_secs();
                left_spans.push(Span::styled(
                    format!(" ✻ running {tool_list} ({duration_secs}s)"),
                    info_style,
                ));
            } else {
                let duration_secs = info.duration.as_secs();
                let mut stats = Vec::new();
                let is_working = info.output_tokens > 0 || info.tool_active;
                let status_label = if !ctx.streaming_active {
                    "Done   "
                } else if is_working {
                    "Working"
                } else {
                    "Waiting"
                };

                if !is_working {
                    let tokens = if info.input_tokens > 0 {
                        info.input_tokens
                    } else {
                        ctx.stats.context_size
                    };
                    if tokens > 0 {
                        stats.push(format!("↑ {} t", format_tokens(tokens)));
                    }
                } else if is_working && info.output_tokens > 0 {
                    stats.push(format!("↓ {} t", format_tokens(info.output_tokens)));
                }

                let stats_str = if stats.is_empty() {
                    format!("({duration_secs}s)")
                } else {
                    format!("({duration_secs}s · {})", stats.join(" · "))
                };
                left_spans.push(Span::styled(
                    format!(" ✻ {status_label} {stats_str}"),
                    info_style,
                ));
            }
        } else if *ctx.status == Status::Streaming {
            left_spans.push(Span::styled(" ✻", theme::current().spinner));
        }

        if let Some(ref warn) = ctx.cache_miss_warning {
            left_spans.push(Span::styled(
                format!(" ⚠ {warn}"),
                theme::current().status_retry_error,
            ));
        }

        if let Some(name) = ctx.session_name {
            left_spans.push(Span::styled(
                format!(" [{name}]"),
                theme::current().status_dim,
            ));
        }

        let mut token_stats_idx: Option<usize> = None;
        let mut token_stats_abbrev: Option<String> = None;
        if ctx.show_token_stats
            && let Some(stats) = ctx.last_turn_stats
        {
            let (full, abbrev) = format_token_stats(stats);
            token_stats_idx = Some(left_spans.len());
            token_stats_abbrev = Some(abbrev);
            left_spans.push(Span::styled(full, theme::current().status_dim));
        }

        if ctx.restoring {
            left_spans.push(Span::styled(" ✻", theme::current().status_notice));
        }

        if let Some(name) = ctx.chat_name {
            left_spans.push(Span::styled(
                format!(" [{name}]"),
                theme::current().status_dim,
            ));
        }

        if !ctx.auto_scroll {
            left_spans.push(Span::styled(
                " auto-scroll paused",
                theme::current().status_dim,
            ));
        }

        if let Some(retry) = ctx.retry_info {
            left_spans.push(Span::styled(
                format!(" {}", retry.message),
                theme::current().status_retry_error,
            ));
            // A fresh API key, or a smaller ask, waits for nothing. With no
            // countdown to run, a frozen "in 0s" would only look stuck, so the
            // banner just stands until the next attempt says something.
            let secs = retry
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs();
            let countdown = if secs > 0 {
                format!(" in {secs}s")
            } else {
                String::new()
            };
            left_spans.push(Span::styled(
                format!(" · retrying{countdown} (#{})", retry.attempt),
                theme::current().status_retry_info,
            ));
        }

        if let Status::Error { message: e, .. } = ctx.status {
            left_spans.push(Span::styled(format!(" {e}"), theme::current().error));
        }

        if let Some((ref msg, style, _)) = self.flash {
            left_spans.push(Span::styled(format!(" {msg}"), style));
        }

        let mut right_spans = Vec::new();

        // An error takes the whole bar over. The label saying the agent
        // approves everything has to survive that, so it is pushed before the
        // error check rather than inside the non-error arm.
        if ctx.yolo {
            right_spans.push(Span::styled(
                YOLO_LABEL,
                theme::dim_style(theme::current().error, YOLO_DIM_FACTOR),
            ));
        }

        if !matches!(ctx.status, Status::Error { .. }) {
            let pct = if ctx.stats.context_window > 0 {
                (ctx.stats.context_size as f64 / ctx.stats.context_window as f64 * 100.0) as u32
            } else {
                0
            };

            // Order: [verbose] [thinking] [fast] mode  ctx/window (pct%) [$cost] [global]  model  cwd
            if ctx.verbose {
                right_spans.push(Span::styled("[verbose] ", theme::current().status_dim));
            }

            if let Some(ref label) = ctx.thinking_label {
                right_spans.push(Span::styled(
                    format!("[{label}] "),
                    theme::current().status_dim,
                ));
            }

            if ctx.fast {
                right_spans.push(Span::styled(
                    format!("{} ", FAST_LABEL.trim()),
                    theme::current().status_dim,
                ));
            }

            if ctx.workflow {
                right_spans.push(Span::styled(WORKFLOW_LABEL, theme::current().status_dim));
            }

            if ctx.restricted {
                right_spans.push(Span::styled(RESTRICTED_LABEL, theme::current().status_dim));
            }

            right_spans.push(Span::styled(
                format!("{}  ", ctx.mode_label),
                ctx.mode_style,
            ));

            let context_style = Style::new().fg(theme::current().foreground);
            let context_text = format!(
                "{}/{} ({}%)",
                format_tokens(ctx.stats.context_size),
                format_tokens(ctx.stats.context_window),
                pct,
            );
            let rest_text = match (
                ctx.stats.cost,
                ctx.stats.list_cost,
                &ctx.stats.subsidy_source,
            ) {
                (Some(cost), Some(list), Some(source)) if list > 0.0 => {
                    format!("{context_text} ${cost:.3} (~${list:.3} {source})  ")
                }
                (Some(cost), _, _) => format!("{context_text} ${cost:.3}  "),
                (None, _, _) => format!("{context_text}  "),
            };
            right_spans.push(Span::styled(rest_text, context_style));

            if let Some(global) = ctx.stats.global_cost.filter(|_| ctx.stats.show_global) {
                let global_text = format!("\u{03a3}${global:.3}  ");
                right_spans.push(Span::styled(global_text, context_style));
            }

            // Model ID: always strip middle path components
            let model_short = shorten_model_id(ctx.model_id);
            let model_idx = right_spans.len();
            right_spans.push(Span::styled(
                model_short.clone(),
                theme::current().status_dim,
            ));

            // CWD at far right, same color as context usage
            right_spans.push(Span::raw("  "));
            let cwd_idx = right_spans.len();
            right_spans.push(Span::styled(self.cwd_branch.clone(), context_style));
            right_spans.push(Span::raw(" "));

            // Adaptive shortening when total exceeds terminal width.
            // Pass 1: abbreviate cwd path components.
            // Pass 2: truncate model with "...".
            // Pass 3: abbreviate left-side token stats to compact form.
            let span_width =
                |spans: &[Span]| -> u16 { spans.iter().map(|s| s.width() as u16).sum() };

            let mut left_w = left_spans
                .iter()
                .map(|s| s.width() as u16)
                .sum::<u16>()
                .max(1);
            if left_w + span_width(&right_spans) > area.width {
                // Compact the left-side token stats first (drop PP/TG, keep
                // CR + hit/miss marker + CH/CM), mirroring model-name compaction.
                if let (Some(idx), Some(abbrev)) = (token_stats_idx, token_stats_abbrev) {
                    left_spans[idx] = Span::styled(abbrev.clone(), theme::current().status_dim);
                    left_w = left_spans
                        .iter()
                        .map(|s| s.width() as u16)
                        .sum::<u16>()
                        .max(1);
                }

                if left_w + span_width(&right_spans) > area.width {
                    right_spans[cwd_idx] =
                        Span::styled(abbreviate_path_components(&self.cwd_branch), context_style);
                }

                if left_w + span_width(&right_spans) > area.width {
                    let overflow =
                        (left_w + span_width(&right_spans)).saturating_sub(area.width) as usize;
                    let model_width = right_spans[model_idx].width();
                    if overflow + 3 < model_width {
                        let keep = model_width - overflow - 3;
                        let end = model_short
                            .char_indices()
                            .nth(keep)
                            .map(|(i, _)| i)
                            .unwrap_or(model_short.len());
                        right_spans[model_idx] = Span::styled(
                            format!("{}...", &model_short[..end]),
                            theme::current().status_dim,
                        );
                    } else {
                        right_spans[model_idx] = Span::styled("...", theme::current().status_dim);
                    }
                }
            }
        }

        let left_width = left_spans
            .iter()
            .map(|s| s.width() as u16)
            .sum::<u16>()
            .max(1);

        let [left_area, right_area] =
            Layout::horizontal([Constraint::Length(left_width), Constraint::Fill(1)]).areas(area);

        frame.render_widget(Paragraph::new(Line::from(left_spans)), left_area);
        frame.render_widget(
            Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right),
            right_area,
        );
    }
}

/// Builds the `show_token_stats` status-bar text in full (`PP/TG/TH/CR/CH/CM`)
/// and abbreviated (`CR/CH/CM` only, dropped when space runs out) forms.
/// Both start with a double leading space, since either can be spliced
/// directly after the previous span. The `CH $.. CM $..` cost figures are
/// omitted entirely when both are zero (e.g. the model has no known
/// pricing) instead of showing a meaningless "CH $0.00 CM $0.00", and `TH`
/// is omitted when the provider reports no thinking tokens.
fn format_token_stats(stats: &TurnStats) -> (String, String) {
    let mark = if stats.last_turn_cache_miss {
        "𐄂"
    } else {
        "✓"
    };
    let cost_suffix = if stats.cache_hit_cost == 0.0 && stats.cache_miss_cost == 0.0 {
        String::new()
    } else {
        format!(
            " CH ${:.2} CM ${:.2}",
            stats.cache_hit_cost, stats.cache_miss_cost
        )
    };
    // Sits next to TG: both describe the output side of the round.
    let thinking = if stats.thinking_tokens > 0 {
        format!(" | TH {}", format_tokens(stats.thinking_tokens))
    } else {
        String::new()
    };
    let reuse_suffix = match stats.reuse_pct {
        Some(pct) => format!(" | P {pct:.1}%"),
        None => String::new(),
    };
    let abbrev = format!(
        "  CR {:.1}% {mark}{cost_suffix}{reuse_suffix}",
        stats.cache_rate * 100.0
    );
    let full = format!(
        "  PP {:.1} t/s | TG {:.1} t/s{thinking} | CR {:.1}% {mark}{cost_suffix}{reuse_suffix}",
        stats.pp_tps,
        stats.tg_tps,
        stats.cache_rate * 100.0,
    );
    (full, abbrev)
}

fn shorten_model_id(model_id: &str) -> String {
    let first = model_id.find('/');
    let last = model_id.rfind('/');
    match (first, last) {
        (Some(f), Some(l)) if f < l => format!("{}/{}", &model_id[..f], &model_id[l + 1..]),
        _ => model_id.to_string(),
    }
}

fn abbreviate_path_components(path: &str) -> String {
    // Separate optional ":branch" suffix (Unix paths never contain ':')
    let (path_part, branch_suffix) = path
        .find(':')
        .map(|i| (&path[..i], &path[i..]))
        .unwrap_or((path, ""));

    let parts: Vec<&str> = path_part.split('/').collect();
    if parts.len() <= 2 {
        return path.to_string();
    }
    let last = parts.len() - 1;
    let abbreviated: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            if i == last || p.is_empty() || p == "~" {
                p.to_string()
            } else {
                p.chars().next().map(|c| c.to_string()).unwrap_or_default()
            }
        })
        .collect();
    format!("{}{}", abbreviated.join("/"), branch_suffix)
}

fn collapse_home(path: &str) -> String {
    let Some(home) = maki_storage::paths::home() else {
        return path.to_string();
    };
    collapse_home_with(path, &home.to_string_lossy())
}

fn collapse_home_with(path: &str, home: &str) -> String {
    path.strip_prefix(home)
        .map(|rest| format!("~{rest}"))
        .unwrap_or_else(|| path.to_string())
}

fn cwd_branch_label() -> String {
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    let label = collapse_home(&cwd);
    match detect_branch(&cwd) {
        Some(branch) => format!("{label}:{branch}"),
        None => label,
    }
}

fn detect_branch(cwd: &str) -> Option<String> {
    let head = std::fs::read_to_string(find_git_dir(Path::new(cwd))?.join("HEAD")).ok()?;
    let head = head.trim();
    head.strip_prefix("ref: refs/heads/")
        .map(str::to_string)
        .or_else(|| Some(head.get(..7)?.to_string()))
}

fn find_git_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    let mut dir = cwd;
    loop {
        let git = dir.join(".git");
        if git.is_dir() {
            return Some(git);
        }
        if let Ok(contents) = std::fs::read_to_string(&git) {
            let path = contents.trim().strip_prefix("gitdir: ")?.trim_start();
            let path = Path::new(path);
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                dir.join(path)
            });
        }
        dir = dir.parent()?;
    }
}

fn spawn_branch_watcher() -> Option<flume::Receiver<()>> {
    use notify::{RecursiveMode, Watcher};

    let cwd = env::current_dir().ok()?;
    let git_dir = find_git_dir(&cwd)?;
    let (tx, rx) = flume::bounded(1);

    std::thread::spawn(move || {
        let Ok(mut watcher) = notify::recommended_watcher(move |res: Result<notify::Event, _>| {
            if res.is_ok_and(|e| e.paths.iter().any(|p| p.ends_with("HEAD"))) {
                let _ = tx.try_send(());
            }
        }) else {
            return;
        };
        if watcher.watch(&git_dir, RecursiveMode::NonRecursive).is_ok() {
            std::thread::park();
        }
    });

    Some(rx)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::repaint::expect::QUIET;
    use tempfile::TempDir;
    use test_case::test_case;

    const FLASH_TTL: Duration = Duration::from_secs(3600);
    const FLASH_MSG: &str = "Copied";
    const EXPECT_FLASH: &str = "a queued message has to reach the bar";
    const EXPECT_EVERY_MESSAGE: &str = "every flashed message has to be shown, in order";
    const EXPECT_DRAINS: &str = "the bar has to end up empty";
    const EXPECT_IDLE: &str = "nothing waiting means no frames to claim";
    const EXPECT_TICKING: &str = "a waiting message has to claim the frames that advance it";
    const EXPECT_NEWEST: &str = "a flash answers the user's last action, not an earlier one";
    const STALE_BRANCH: &str = "/nowhere:gone";
    const BAR_WIDTH: u16 = 120;
    const MODEL_ID: &str = "test-model";
    const CONTEXT_SIZE: u32 = 12_000;
    const CHAT_COST: f64 = 0.25;
    const CHAT_COST_TEXT: &str = "$0.250";
    const SESSION_COST: f64 = 1.5;
    const SESSION_COST_TEXT: &str = "\u{03a3}$1.500";
    const SIGMA: char = '\u{03a3}';
    const RETRY_MESSAGE: &str = "rate limited";
    const RETRY_ATTEMPT: u32 = 2;
    const COUNTDOWN: &str = "retrying in";
    /// Long enough that the countdown cannot lapse mid-render.
    const RETRY_DELAY: Duration = Duration::from_secs(600);

    fn render(global_cost: Option<f64>, show_global: bool) -> String {
        draw(&ctx_of(&Status::Idle, global_cost, show_global))
    }

    fn draw(ctx: &StatusBarContext<'_>) -> String {
        let bar = StatusBar::new(FLASH_TTL);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(BAR_WIDTH, 1)).unwrap();
        terminal.draw(|f| bar.view(f, f.area(), ctx)).unwrap();
        crate::components::buffer_text(terminal.backend().buffer())
    }

    fn ctx_of<'a>(
        status: &'a Status,
        global_cost: Option<f64>,
        show_global: bool,
    ) -> StatusBarContext<'a> {
        StatusBarContext {
            status,
            mode_label: "build".into(),
            mode_style: Style::new(),
            model_id: MODEL_ID,
            stats: UsageStats {
                global_cost,
                context_size: CONTEXT_SIZE,
                cost: Some(CHAT_COST),
                list_cost: None,
                subsidy_source: None,
                context_window: crate::components::TEST_CONTEXT_WINDOW,
                show_global,
            },
            auto_scroll: true,
            chat_name: None,
            session_name: None,
            retry_info: None,
            thinking_label: None,
            fast: false,
            workflow: false,
            restricted: false,
            restoring: false,
            streaming_info: None,
            streaming_active: false,
            verbose: false,
            last_turn_stats: None,
            show_token_stats: false,
            cache_miss_warning: None,
            yolo: false,
        }
    }

    /// The sigma is the whole session's bill, and only the session can hand it
    /// over. Pricing the focused chat's counters instead (what the bar used to
    /// do) tells the user a paid session was free, or bills another chat's
    /// tokens at this model's rates. A lone chat has nothing extra to show.
    #[test_case(Some(SESSION_COST), true  => true  ; "subagents_add_the_session_total")]
    #[test_case(Some(SESSION_COST), false => false ; "single_chat_shows_its_own_cost_only")]
    #[test_case(None,               true  => false ; "unpriced_session_claims_nothing")]
    fn session_total_appears_only_when_there_is_one_to_show(
        global_cost: Option<f64>,
        show_global: bool,
    ) -> bool {
        let text = render(global_cost, show_global);
        assert_eq!(text.matches(CHAT_COST_TEXT).count(), 1, "{text}");
        let shown = text.matches(SESSION_COST_TEXT).count() == 1;
        assert_eq!(
            text.contains(SIGMA),
            shown,
            "a sigma carrying another number is a misrender: {text}"
        );
        shown
    }

    #[test_case("/home/user/projects/app", "/home/user", "~/projects/app" ; "inside_home")]
    #[test_case("/tmp/other", "/home/user", "/tmp/other"                  ; "outside_home")]
    #[test_case("/home/user", "/home/user", "~"                           ; "exact_home")]
    fn collapse_home_cases(path: &str, home: &str, expected: &str) {
        assert_eq!(collapse_home_with(path, home), expected);
    }

    fn tmp_with_head(content: Option<&str>) -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        if let Some(head) = content {
            let git = dir.path().join(".git");
            fs::create_dir(&git).unwrap();
            fs::write(git.join("HEAD"), head).unwrap();
        }
        let path = dir.path().to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn detect_branch_from_worktree() {
        let dir = TempDir::new().unwrap();
        let wt_head = dir.path().join("main/.git/worktrees/wt");
        fs::create_dir_all(&wt_head).unwrap();
        fs::write(dir.path().join("main/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_head.join("HEAD"), "ref: refs/heads/db/worktree-branch\n").unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir(&wt).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_head.display())).unwrap();
        assert_eq!(
            detect_branch(&wt.to_string_lossy()),
            Some("db/worktree-branch".to_string())
        );
    }

    #[test_case(Some("ref: refs/heads/feature/foo\n"), Some("feature/foo") ; "regular_ref")]
    #[test_case(Some("abc1234deadbeef\n"),            Some("abc1234")      ; "detached_head")]
    #[test_case(None,                                 None                 ; "no_git_dir")]
    fn detect_branch_cases(head: Option<&str>, expected: Option<&str>) {
        let (_dir, path) = tmp_with_head(head);
        assert_eq!(detect_branch(&path), expected.map(String::from));
    }

    #[test]
    fn detect_branch_from_subdirectory() {
        let (_dir, path) = tmp_with_head(Some("ref: refs/heads/main\n"));
        let sub = Path::new(&path).join("sub");
        fs::create_dir(&sub).unwrap();
        assert_eq!(
            detect_branch(&sub.to_string_lossy()),
            Some("main".to_string())
        );
    }

    /// Once the flash is gone nothing clears the debt, so only the tick that
    /// removes it may report a change, or the loop never settles. The two
    /// lifetimes stand in for time passing: rewinding an `Instant` by an hour
    /// panics on a machine that booted less than an hour ago.
    #[test_case(false, FLASH_TTL      => Dirty::NO  ; "no_flash")]
    #[test_case(true,  FLASH_TTL      => Dirty::NO  ; "flash_still_visible")]
    #[test_case(true,  Duration::ZERO => Dirty::YES ; "flash_expired")]
    fn clear_expired_hint_owes_the_frame_only_once(flashing: bool, ttl: Duration) -> Dirty {
        let mut bar = StatusBar::new(ttl);
        if flashing {
            bar.flash(FLASH_MSG.into());
        }

        let first = bar.clear_expired_hint();
        assert_eq!(bar.clear_expired_hint(), Dirty::NO, "{QUIET}");
        first
    }

    /// A toggle says what just happened, and the user is looking when it
    /// does. Queuing these would answer the press before last.
    #[test]
    fn flashing_replaces_what_is_showing() {
        let mut bar = StatusBar::new(FLASH_TTL);

        bar.flash("enabled".into());
        bar.flash("disabled".into());

        assert_eq!(bar.flash_text(), Some("disabled"), "{EXPECT_NEWEST}");
        assert_eq!(
            bar.cadence(&Status::Idle, false, false),
            Cadence::IDLE,
            "{EXPECT_IDLE}"
        );
    }

    #[test]
    fn every_queued_message_gets_its_turn() {
        let mut bar = StatusBar::new(Duration::ZERO);
        let msgs = ["first", "second", "third"];

        for msg in msgs {
            bar.queue_flash((*msg).into());
        }

        let mut seen = Vec::new();
        for _ in 0..msgs.len() {
            seen.push(bar.flash_text().expect(EXPECT_FLASH).to_owned());
            let _ = bar.clear_expired_hint();
        }

        assert_eq!(seen, msgs, "{EXPECT_EVERY_MESSAGE}");
        assert_eq!(bar.flash_text(), None, "{EXPECT_DRAINS}");
    }

    #[test]
    fn a_queue_claims_frames() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.queue_flash(FLASH_MSG.into());
        assert_eq!(
            bar.cadence(&Status::Idle, false, false),
            Cadence::IDLE,
            "{EXPECT_IDLE}"
        );

        bar.queue_flash(FLASH_MSG.into());

        assert_eq!(
            bar.cadence(&Status::Idle, false, false),
            Cadence::SPINNER,
            "{EXPECT_TICKING}"
        );
    }

    #[test]
    fn clearing_hands_the_line_to_what_is_waiting() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.queue_flash("first".into());
        bar.queue_flash("second".into());

        bar.clear_flash();
        assert_eq!(bar.flash_text(), Some("second"), "{EXPECT_EVERY_MESSAGE}");

        bar.clear_flash();
        assert_eq!(bar.flash_text(), None, "{EXPECT_DRAINS}");
        assert_eq!(
            bar.cadence(&Status::Idle, false, false),
            Cadence::IDLE,
            "{EXPECT_IDLE}"
        );
    }

    /// The watcher fires for any write near `.git/HEAD`, most of which leave
    /// the branch alone, so repainting on each one means a repaint per commit,
    /// stash and index refresh while a build touches the repo. Either way the
    /// poll has to leave the bounded channel empty, or the watcher's
    /// `try_send` drops the next real switch.
    #[test_case(false => Dirty::NO  ; "unchanged_branch")]
    #[test_case(true  => Dirty::YES ; "switched_branch")]
    fn poll_branch_update_reports_only_real_changes(stale: bool) -> Dirty {
        let label = cwd_branch_label();
        let (tx, rx) = flume::bounded(1);
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = if stale {
            STALE_BRANCH.into()
        } else {
            label.clone()
        };
        bar.branch_update_rx = Some(rx);
        tx.send(()).unwrap();

        let dirty = bar.poll_branch_update();
        assert_eq!(bar.cwd_branch, label);
        assert!(
            tx.try_send(()).is_ok(),
            "a full channel makes the watcher drop the next switch"
        );
        dirty
    }

    #[test_case(false => false ; "a_yolo_bar_stays_quiet")]
    #[test_case(true  => true  ; "yolo_is_advertised")]
    fn the_bar_advertises_yolo(yolo: bool) -> bool {
        let mut ctx = ctx_of(&Status::Idle, None, false);
        ctx.yolo = yolo;
        draw(&ctx).contains(YOLO_LABEL.trim())
    }

    #[test]
    fn an_error_does_not_hide_yolo() {
        let status = Status::Error {
            message: "something went wrong".into(),
            since: Instant::now(),
        };
        let mut ctx = ctx_of(&status, None, false);
        ctx.yolo = true;

        let text = draw(&ctx);
        assert!(text.contains(YOLO_LABEL.trim()), "{text}");
    }

    /// A restricted folder says so for the whole session: the startup card is
    /// long gone by the time the user wonders why their project config did
    /// nothing.
    #[test_case(true  => true  ; "a_restricted_folder_says_so")]
    #[test_case(false => false ; "a_trusted_folder_stays_quiet")]
    fn the_bar_advertises_restricted(restricted: bool) -> bool {
        let mut ctx = ctx_of(&Status::Idle, None, false);
        ctx.restricted = restricted;

        draw(&ctx).contains(RESTRICTED_LABEL.trim())
    }

    /// A key rotation and a shrunk output budget both retry with no delay, so
    /// their banner has nothing to count down and must not freeze on "in 0s".
    #[test_case(Duration::ZERO => false ; "an_instant_retry_has_no_countdown")]
    #[test_case(RETRY_DELAY    => true  ; "a_delayed_retry_counts_down")]
    fn the_retry_banner_counts_down_only_when_there_is_a_wait(delay: Duration) -> bool {
        let retry = RetryInfo {
            attempt: RETRY_ATTEMPT,
            message: RETRY_MESSAGE.into(),
            deadline: Instant::now() + delay,
        };
        let mut ctx = ctx_of(&Status::Streaming, None, false);
        ctx.retry_info = Some(&retry);

        let text = draw(&ctx);
        assert!(text.contains(RETRY_MESSAGE), "{text}");
        assert!(
            text.contains(&format!("(#{RETRY_ATTEMPT})")),
            "the attempt number survives either way: {text}"
        );
        text.contains(COUNTDOWN)
    }

    #[test_case("llama-cpp//mnt/commons/models/Qwen3.gguf", "llama-cpp/Qwen3.gguf" ; "strips_middle")]
    #[test_case("llama-cpp/Qwen3.gguf", "llama-cpp/Qwen3.gguf"                    ; "single_slash_unchanged")]
    #[test_case("gpt-4", "gpt-4"                                                   ; "no_slash_unchanged")]
    #[test_case("a/b/c/d", "a/d"                                                   ; "many_segments")]
    fn shorten_model_id_cases(input: &str, expected: &str) {
        assert_eq!(shorten_model_id(input), expected);
    }

    #[test_case("~/git/maki/target/release:main", "~/g/m/t/release:main" ; "typical_path_with_branch")]
    #[test_case("~/git/maki:feature/foo", "~/g/maki:feature/foo"         ; "branch_with_slash")]
    #[test_case("~/git/maki", "~/g/maki"                                 ; "no_branch")]
    #[test_case("~/maki", "~/maki"                                        ; "short_path_unchanged")]
    #[test_case("/home/user/proj/src:main", "/h/u/p/src:main"            ; "absolute_path")]
    fn abbreviate_path_cases(input: &str, expected: &str) {
        assert_eq!(abbreviate_path_components(input), expected);
    }

    #[test]
    fn clear_flash_removes_flash() {
        let mut bar = StatusBar::new(Duration::from_secs(999));
        bar.flash("Copied".into());
        bar.clear_flash();
        assert!(bar.flash.is_none());
    }

    fn turn_stats(cache_hit_cost: f64, cache_miss_cost: f64) -> TurnStats {
        TurnStats {
            pp_tps: 12.3,
            tg_tps: 45.6,
            thinking_tokens: 0,
            cache_rate: 0.5,
            last_turn_cache_miss: false,
            cache_hit_cost,
            cache_miss_cost,
            reuse_pct: None,
        }
    }

    #[test]
    fn format_token_stats_omits_thinking_when_provider_reports_none() {
        let (full, abbrev) = format_token_stats(&turn_stats(0.0, 0.0));
        assert!(!full.contains("TH"), "full: {full:?}");
        assert!(!abbrev.contains("TH"), "abbrev: {abbrev:?}");
    }

    #[test]
    fn format_token_stats_shows_thinking_tokens_next_to_tg() {
        let stats = TurnStats {
            thinking_tokens: 1_234,
            ..turn_stats(0.0, 0.0)
        };
        let (full, abbrev) = format_token_stats(&stats);
        assert!(
            full.contains("TG 45.6 t/s | TH 1.2k | CR"),
            "full: {full:?}"
        );
        // The abbreviated form is what survives a narrow terminal; thinking
        // is a nice-to-have and drops out with PP/TG.
        assert!(!abbrev.contains("TH"), "abbrev: {abbrev:?}");
    }

    #[test]
    fn format_token_stats_omits_cost_when_both_zero() {
        let (full, abbrev) = format_token_stats(&turn_stats(0.0, 0.0));
        assert!(!full.contains("CH $"), "full: {full:?}");
        assert!(!full.contains("CM $"), "full: {full:?}");
        assert!(!abbrev.contains("CH $"), "abbrev: {abbrev:?}");
        assert!(!abbrev.contains("CM $"), "abbrev: {abbrev:?}");
    }

    #[test]
    fn format_token_stats_shows_cost_when_either_nonzero() {
        let (full, _) = format_token_stats(&turn_stats(0.0, 0.01));
        assert!(full.contains("CH $0.00 CM $0.01"), "full: {full:?}");

        let (full, _) = format_token_stats(&turn_stats(0.02, 0.0));
        assert!(full.contains("CH $0.02 CM $0.00"), "full: {full:?}");
    }

    #[test]
    fn format_token_stats_appends_reuse_pct() {
        let stats = TurnStats {
            reuse_pct: Some(87.3),
            ..turn_stats(0.0, 0.0)
        };
        let (full, abbrev) = format_token_stats(&stats);
        assert!(full.contains(" | P 87.3%"), "full: {full:?}");
        assert!(abbrev.contains(" | P 87.3%"), "abbrev: {abbrev:?}");
    }

    #[test]
    fn format_token_stats_hides_reuse_pct_when_none() {
        let (full, abbrev) = format_token_stats(&turn_stats(0.0, 0.0));
        assert!(!full.contains(" | P "), "full: {full:?}");
        assert!(!abbrev.contains(" | P "), "abbrev: {abbrev:?}");
    }

    #[test]
    fn format_token_stats_both_forms_start_with_a_space() {
        let (full, abbrev) = format_token_stats(&turn_stats(0.0, 0.0));
        assert!(full.starts_with(' '), "full: {full:?}");
        assert!(abbrev.starts_with(' '), "abbrev: {abbrev:?}");
    }
}
