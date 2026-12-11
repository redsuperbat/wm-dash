//! Workmux agent dashboard: agent list on the left, live preview of the selected agent on the right.

mod app;
mod config;
mod tmux;
mod ui;

use anyhow::Result;
use app::{Agent, App, Preview};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode,
    KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{BufRead, Stdout, Write, stdout};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::time::Duration;
use tmux::{PreviewMsg, PreviewReq};

/// Everything the main loop reacts to. Workers send these; the loop blocks until one arrives.
pub enum Msg {
    Term(Event),
    Agents(Vec<Agent>),
    /// Listing the agents failed: the error, on one line.
    ListError(String),
    Preview(Preview),
    /// Time to step the spinner.
    Tick,
}

/// What a key press asks the main loop to do besides updating state.
enum Action {
    Quit,
    Jump,
    Lazygit,
    Nvim,
    Shell,
    Pr,
    Remove,
    /// Start an agent on this Linear ticket.
    Linear(String),
    New,
}

fn tui_on() -> Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste, EnableMouseCapture)?;
    Ok(())
}

fn tui_off() {
    let _ = disable_raw_mode();
    let _ =
        execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, crossterm::cursor::Show, LeaveAlternateScreen);
}

/// Undo the fit and give the terminal back. Safe to call more than once.
fn restore() {
    tmux::set_fitting(false);
    tui_off();
}

/// Restore, and stop tmux copying the previewed pane's output to us.
fn exit_cleanup() {
    restore();
    tmux::stop_watching();
}

fn main() -> Result<()> {
    config::load()?;
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        exit_cleanup();
        prev(info);
        std::process::exit(101);
    }));
    // The popup closing sends SIGHUP; restore the tmux layout before we go.
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ])?;
    std::thread::spawn(move || {
        if let Some(sig) = signals.forever().next() {
            exit_cleanup();
            std::process::exit(128 + sig);
        }
    });

    tui_on()?;
    let res = run();
    exit_cleanup();
    res
}

fn run() -> Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let (tx, rx) = mpsc::channel();
    let (refresh_tx, refresh_rx) = mpsc::channel();
    let (req_tx, req_rx) = mpsc::channel();
    let (pause_tx, pause_rx) = mpsc::sync_channel(0);
    std::thread::spawn({
        let tx = tx.clone();
        move || tmux::list_worker(tx, refresh_rx)
    });
    std::thread::spawn({
        let (tx, notify) = (tx.clone(), req_tx.clone());
        move || tmux::preview_worker(tx, req_rx, notify)
    });
    std::thread::spawn({
        let tx = tx.clone();
        move || {
            while tx.send(Msg::Tick).is_ok() {
                std::thread::sleep(ui::SPINNER_INTERVAL);
            }
        }
    });
    let err_tx = tx.clone();
    std::thread::spawn(move || input_worker(tx, pause_rx));
    let (mouse_tx, mouse_rx) = mpsc::channel();
    std::thread::spawn(move || tmux::mouse_worker(mouse_rx));

    let mut app = App::default();
    // A mouse press started over the preview and has not been released.
    let mut grabbed = false;
    let mut req = None;
    terminal.draw(|f| ui::draw(f, &app))?;
    // The list as last drawn: a tick redraws only when a spinner frame or an age changed it.
    let mut drawn_rows = ui::list_rows(&app);
    loop {
        let mut dirty = false;
        let mut tick = false;
        let mut action = None;
        // Block for the next message, then take whatever else is queued before drawing once.
        for msg in std::iter::once(rx.recv()?).chain(rx.try_iter()) {
            // Mouse moves change nothing on screen.
            let moved = matches!(&msg, Msg::Term(Event::Mouse(m)) if m.kind == MouseEventKind::Moved);
            dirty |= !matches!(msg, Msg::Tick) && !moved;
            match msg {
                Msg::Agents(agents) => {
                    // Drop a new agent's placeholder if its pane closed before the agent started.
                    if let Some(p) = &app.pending
                        && tmux::tmux(&["list-panes", "-t", &p.pane_id]).is_none()
                    {
                        app.pending = None;
                    }
                    app.loaded = true;
                    app.error = None;
                    app.set_agents(agents)
                }
                Msg::ListError(e) => app.error = Some(e),
                Msg::Preview(p) => {
                    // Repaint everything on a switch. ratatui only redraws cells it thinks
                    // changed, and the terminal can disagree with it on how wide a character is
                    // (emoji like ⚠️ under tmux), so cells of the old pane would stay behind.
                    if app.preview.as_ref().is_none_or(|old| old.pane != p.pane) {
                        terminal.clear()?;
                    }
                    app.preview = Some(p)
                }
                Msg::Tick => tick = true,
                Msg::Term(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                    action = handle_key(&mut app, k, &mouse_tx)
                }
                Msg::Term(Event::Paste(text)) if app.ticket.is_some() => {
                    app.ticket.as_mut().unwrap().extend(text.chars().filter(|c| !c.is_whitespace()))
                }
                Msg::Term(Event::Paste(text)) if app.insert => {
                    if let Some(a) = app.selected() {
                        tmux::paste(&a.pane_id, &text);
                    }
                }
                Msg::Term(Event::Mouse(m))
                    if m.kind == MouseEventKind::Down(MouseButton::Left)
                        && m.column < ui::list_width(terminal.size()?.width) =>
                {
                    // A click in the list selects the agent under it.
                    grabbed = false;
                    if let Some(n) = ui::agent_at(&app, terminal.size()?.into(), m.row) {
                        app.sel = n;
                    }
                }
                Msg::Term(Event::Mouse(m)) => {
                    // Pass the mouse to the agent at the same spot inside its pane, so scrolling,
                    // hovering, selecting text and clicking work as in the pane itself. Presses,
                    // moves and the wheel must be over the preview. Drags and releases follow a
                    // press that started there, wherever they go, so a selection dragged out of
                    // the preview still ends.
                    let p = ui::preview_area(terminal.size()?.into());
                    let over = p.contains((m.column, m.row).into());
                    let send = match m.kind {
                        MouseEventKind::Drag(_) => grabbed,
                        MouseEventKind::Up(_) => std::mem::take(&mut grabbed),
                        MouseEventKind::Down(_) => {
                            grabbed = over;
                            over
                        }
                        _ => over,
                    };
                    if let Some(a) = app.selected()
                        && send
                    {
                        let x = m.column.saturating_sub(p.x).min(p.width.saturating_sub(1));
                        let y = m.row.saturating_sub(p.y).min(p.height.saturating_sub(1));
                        let _ = mouse_tx.send(tmux::MouseReq {
                            pane: a.pane_id.clone(),
                            seq: app::mouse_seq(m.kind, m.modifiers, x, y),
                            class: app::MouseClass::of(m.kind),
                        });
                    }
                }
                Msg::Term(_) => {}
            }
            if action.is_some() {
                break;
            }
        }

        let selected = app.selected().cloned();
        match (action, selected) {
            (Some(Action::Quit), _) => return Ok(()),
            (Some(Action::Jump), Some(a)) => {
                // Give the window its own size back before showing it: a window fitted wider than
                // the terminal, drawn under our popup, sends tmux 3.7 into an endless redraw.
                tmux::set_fitting(false);
                tmux::tmux(&["switch-client", "-t", &a.pane_id]);
                return Ok(());
            }
            (Some(Action::New), Some(a)) => {
                if let Some(pane) = tmux::new_agent(&a) {
                    app.add_pending(&a, pane);
                }
                let _ = refresh_tx.send(());
            }
            (Some(Action::Remove), Some(a)) => match remove(&a) {
                Ok(()) => {
                    let _ = refresh_tx.send(());
                }
                // Shown in the footer until the next poll.
                Err(e) => app.error = Some(e),
            },
            (Some(Action::Linear(id)), Some(a)) => {
                // In the background: fetching and setting up the worktree take a while.
                let dir = a.project_path.or(a.workdir).unwrap_or_else(|| ".".into());
                let (tx, refresh) = (err_tx.clone(), refresh_tx.clone());
                std::thread::spawn(move || {
                    if let Err(e) = linear(&dir, &id) {
                        let _ = tx.send(Msg::ListError(e));
                    }
                    let _ = refresh.send(());
                });
            }
            (Some(action), Some(a)) => {
                suspend(&mut terminal, &pause_tx, || run_external(&action, &a))?;
                let _ = refresh_tx.send(());
            }
            _ => {}
        }
        // Point the preview worker at the selected agent, sized to the preview.
        let p = ui::preview_area(terminal.size()?.into());
        let new_req = app.selected().map(|a| PreviewReq { pane: a.pane_id.clone(), width: p.width, height: p.height });
        if new_req != req {
            req = new_req;
            req_tx.send(PreviewMsg::Req(req.clone()))?;
        }

        if dirty || tick {
            let rows = ui::list_rows(&app);
            if dirty || rows != drawn_rows {
                terminal.draw(|f| ui::draw(f, &app))?;
                drawn_rows = rows;
            }
        }
    }
}

fn handle_key(app: &mut App, k: KeyEvent, mouse: &Sender<tmux::MouseReq>) -> Option<Action> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if app.insert {
        if ctrl && k.code == KeyCode::Char('q') {
            app.insert = false;
        } else if let (Some(a), Some(key)) = (app.selected(), app::tmux_key(k)) {
            tmux::send_key(&a.pane_id, &key);
        }
        return None;
    }
    if app.confirm {
        return match k.code {
            KeyCode::Enter => {
                app.confirm = false;
                Some(Action::Remove)
            }
            KeyCode::Esc => {
                app.confirm = false;
                None
            }
            KeyCode::Char('c') if ctrl => Some(Action::Quit),
            // Anything else leaves the question up.
            _ => None,
        };
    }
    if let Some(id) = &mut app.ticket {
        match k.code {
            KeyCode::Enter => {
                let id = app.ticket.take().unwrap_or_default();
                return (!id.trim().is_empty()).then(|| Action::Linear(id.trim().to_string()));
            }
            KeyCode::Esc => app.ticket = None,
            KeyCode::Char('c') if ctrl => return Some(Action::Quit),
            KeyCode::Backspace => {
                id.pop();
            }
            KeyCode::Char(c) if !ctrl => id.push(c),
            _ => {}
        }
        return None;
    }
    if app.help {
        // Any key closes the help; ctrl+c still quits.
        app.help = false;
        return (ctrl && k.code == KeyCode::Char('c')).then_some(Action::Quit);
    }
    match k.code {
        KeyCode::Char('c') if ctrl => return Some(Action::Quit),
        // Page through the agent's own pane, which scrolls the preview.
        KeyCode::Char(c @ ('u' | 'd')) if ctrl => {
            if let Some(a) = app.selected() {
                tmux::send_key(&a.pane_id, if c == 'u' { "PPage" } else { "NPage" });
            }
        }
        // Line steps, as in vim: one mouse wheel notch, as over the preview.
        KeyCode::Char(c @ ('y' | 'e')) if ctrl => {
            let wheel = if c == 'y' { MouseEventKind::ScrollUp } else { MouseEventKind::ScrollDown };
            if let Some(a) = app.selected() {
                let _ = mouse.send(tmux::MouseReq {
                    pane: a.pane_id.clone(),
                    seq: app::mouse_seq(wheel, KeyModifiers::NONE, 0, 0),
                    class: app::MouseClass::Other,
                });
            }
        }
        _ if ctrl => {}
        KeyCode::Char('j') | KeyCode::Down => app.move_sel(true),
        KeyCode::Char('k') | KeyCode::Up => app.move_sel(false),
        KeyCode::Tab => app.next_needing(true),
        KeyCode::BackTab => app.next_needing(false),
        KeyCode::Char('i') => app.insert = app.selected().is_some(),
        KeyCode::Enter => return Some(Action::Jump),
        KeyCode::Char('l') => return Some(Action::Lazygit),
        KeyCode::Char('v') => return Some(Action::Nvim),
        KeyCode::Char('t') => return Some(Action::Shell),
        KeyCode::Char('g') => return Some(Action::Pr),
        // An empty session has no agent to remove; its pane is yours.
        KeyCode::Char('r') => app.confirm = app.selected().is_some_and(|a| !a.session_only),
        KeyCode::Char('n') => return Some(Action::New),
        KeyCode::Char('N') => app.ticket = app.selected().map(|_| String::new()),
        KeyCode::Char('?') => app.help = true,
        KeyCode::Char('q') => return Some(Action::Quit),
        _ => {}
    }
    None
}

/// Read terminal events and forward them. A message on `pause` stops reading until the sender
/// it carries is dropped, so a suspended program (lazygit, nvim) gets the keys instead.
fn input_worker(tx: Sender<Msg>, pause: Receiver<Receiver<()>>) {
    loop {
        // The timeout only bounds how long a pause request waits; input wakes it right away.
        let ready = event::poll(Duration::from_millis(50));
        if let Ok(resume) = pause.try_recv() {
            let _ = resume.recv();
            continue;
        }
        match ready.and_then(|r| if r { event::read().map(Some) } else { Ok(None) }) {
            Ok(Some(ev)) => {
                if tx.send(Msg::Term(ev)).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(_) => return,
        }
    }
}

/// Give the terminal to `f`, then take it back with a full redraw.
fn suspend(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    pause: &SyncSender<Receiver<()>>,
    f: impl FnOnce(),
) -> Result<()> {
    let (resume, paused) = mpsc::channel();
    // A rendezvous channel: this returns once the input worker has stopped reading.
    pause.send(paused).map_err(|_| anyhow::anyhow!("input worker stopped"))?;
    restore();
    f();
    tui_on()?;
    terminal.clear()?;
    tmux::set_fitting(true);
    drop(resume);
    Ok(())
}

fn run_external(action: &Action, a: &Agent) {
    let Some(workdir) = a.workdir.as_deref() else { return };
    match action {
        Action::Lazygit => {
            let _ = in_env(workdir, "lazygit").args(["-p", workdir]).status();
        }
        Action::Nvim => {
            let _ = in_env(workdir, "nvim").status();
        }
        Action::Shell => {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
            let _ = Command::new(shell).current_dir(workdir).status();
        }
        Action::Pr => {
            // Open the branch's PR, or the create-PR page if there is none yet.
            let open = |args: &[&str]| in_env(workdir, "gh").args(args).status().is_ok_and(|s| s.success());
            if !open(&["pr", "view", "--web"]) && !open(&["pr", "create", "--web"]) {
                ask("gh could not open a PR, press enter to go back");
            }
        }
        Action::Quit | Action::Jump | Action::New | Action::Remove | Action::Linear(_) => {}
    }
}

/// Remove the agent's worktree, window and branch, already confirmed in the dashboard. In the
/// main checkout there is no worktree, so just close the agent's pane.
fn remove(a: &Agent) -> Result<(), String> {
    if a.is_main_checkout() {
        tmux::tmux(&["kill-pane", "-t", &a.pane_id]);
        return Ok(());
    }
    let dir = a.project_path.as_deref().or(a.workdir.as_deref()).unwrap_or(".");
    let out = Command::new("workmux")
        .args(["remove", "--force", &a.worktree])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("remove: {e}"))?;
    checked("remove", &out)
}

/// Start an agent on a Linear ticket, which it reads with its own Linear MCP tools. The branch is
/// the ticket id, so Linear links it and its PR to the ticket. It branches from the remote's
/// default branch, fetched first, so it starts from what is merged rather than a stale main.
/// Its window opens in the background, so the dashboard keeps focus.
fn linear(dir: &str, id: &str) -> Result<(), String> {
    let git = |args: &[&str]| {
        let out = Command::new("git").args(args).current_dir(dir).output().ok();
        out.filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    git(&["fetch", "origin"]).ok_or("git fetch origin failed")?;
    let base = git(&["rev-parse", "--abbrev-ref", "origin/HEAD"]).unwrap_or_else(|| "origin/main".into());
    let id = id.to_uppercase();
    let prompt = format!(
        "Read Linear ticket {id} with your Linear MCP tools, including its comments. Assign it to me, \
         set it to In Progress, then fix it. Do not commit your work or open a PR: I will review it first."
    );
    let out = Command::new("workmux")
        .args(["add", "--background", "--base", &base, "-p", &prompt, &id.to_lowercase()])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("workmux add: {e}"))?;
    checked("workmux add", &out)
}

/// Ok if the command succeeded, else its last line of output, stderr first, for the footer.
fn checked(what: &str, out: &std::process::Output) -> Result<(), String> {
    if out.status.success() {
        return Ok(());
    }
    let (err, std) = (String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let last = |s: &str| s.lines().rfind(|l| !l.trim().is_empty()).map(str::to_string);
    Err(format!("{what}: {}", last(&err).or(last(&std)).unwrap_or("exited with an error".into())))
}

/// `prog` in `workdir` with its direnv environment loaded, as a shell there would have it. Runs
/// `prog` plain when there is no allowed .envrc, since `direnv exec` refuses a blocked one.
fn in_env(workdir: &str, prog: &str) -> Command {
    let status = Command::new("direnv").args(["status", "--json"]).current_dir(workdir).output().ok();
    let allowed = status
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .is_some_and(|v| v["state"]["foundRC"]["allowed"] == 0);
    let mut cmd = Command::new(if allowed { "direnv" } else { prog });
    if allowed {
        cmd.args(["exec", ".", prog]);
    }
    cmd.current_dir(workdir);
    cmd
}

fn ask(prompt: &str) -> String {
    print!("{prompt}");
    let _ = stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_asks_first() {
        let (tx, _rx) = mpsc::channel();
        let key = |app: &mut App, code| handle_key(app, KeyEvent::from(code), &tx);
        let wt = Agent { worktree: "wt".into(), ..Default::default() };
        let mut app = App { agents: vec![wt], ..Default::default() };
        assert!(key(&mut app, KeyCode::Char('r')).is_none() && app.confirm);
        // Other keys leave the question up; esc dismisses it.
        assert!(key(&mut app, KeyCode::Char('j')).is_none() && app.confirm);
        assert!(key(&mut app, KeyCode::Esc).is_none() && !app.confirm);
        key(&mut app, KeyCode::Char('r'));
        assert!(matches!(key(&mut app, KeyCode::Enter), Some(Action::Remove)) && !app.confirm);
        // An empty session has no agent to remove: no question.
        let empty = Agent { session_only: true, ..Default::default() };
        let mut app = App { agents: vec![empty], ..Default::default() };
        key(&mut app, KeyCode::Char('r'));
        assert!(!app.confirm);
    }

    #[test]
    fn ticket_input() {
        let (tx, _rx) = mpsc::channel();
        let key = |app: &mut App, code| handle_key(app, KeyEvent::from(code), &tx);
        let mut app = App { agents: vec![Agent::default()], ..Default::default() };
        key(&mut app, KeyCode::Char('N'));
        // Keys type into the box rather than act: q does not quit.
        for c in "NOR-12q".chars() {
            assert!(key(&mut app, KeyCode::Char(c)).is_none());
        }
        key(&mut app, KeyCode::Backspace);
        assert!(matches!(key(&mut app, KeyCode::Enter), Some(Action::Linear(id)) if id == "NOR-12"));
        assert!(app.ticket.is_none());
        // Empty or cancelled starts nothing.
        key(&mut app, KeyCode::Char('N'));
        assert!(key(&mut app, KeyCode::Enter).is_none() && app.ticket.is_none());
        key(&mut app, KeyCode::Char('N'));
        key(&mut app, KeyCode::Char('x'));
        assert!(key(&mut app, KeyCode::Esc).is_none() && app.ticket.is_none());
    }
}
