use std::{
    error::Error,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, SyncSender, TryRecvError},
    },
    thread,
    time::Duration,
};

use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};
use unicode_width::UnicodeWidthChar;

use crate::{
    azure::AzureCli,
    cache::Cache,
    matcher::{name_fragments, ranked_indices, ranked_tenant_indices},
    model::{
        Subscription, Tenant, TenantDescription, active_subscription_id, tenants_from_subscriptions,
    },
};

enum InitialLoad {
    Accounts { refresh: bool },
    TenantMetadata,
    Ready,
}

#[derive(Debug)]
enum LoadedAccounts {
    RefreshStarted,
    Cached(Vec<Subscription>, Vec<TenantDescription>),
    Subscriptions(Arc<Vec<Subscription>>),
    Tenants(Vec<TenantDescription>),
    Failed(String),
}

struct AccountLoader {
    accounts: Receiver<LoadedAccounts>,
    refresh: SyncSender<()>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PickerChoice {
    pub selected: Subscription,
    pub previous_active_id: Option<String>,
    pub from_cache: bool,
}

pub fn choose_subscription(
    azure: AzureCli,
    refresh: bool,
) -> Result<Option<PickerChoice>, Box<dyn Error>> {
    choose(azure, refresh, false)
}

pub fn choose_tenant(
    azure: AzureCli,
    refresh: bool,
) -> Result<Option<PickerChoice>, Box<dyn Error>> {
    choose(azure, refresh, true)
}

pub fn choose_from_query(
    azure: AzureCli,
    subscriptions: Vec<Subscription>,
    descriptions: Option<Vec<TenantDescription>>,
    query: String,
    tenant_mode: bool,
    shortlist: Option<Vec<usize>>,
) -> Result<Option<PickerChoice>, Box<dyn Error>> {
    let initial_load = if descriptions.is_some() {
        InitialLoad::Ready
    } else {
        InitialLoad::TenantMetadata
    };
    let app = App::from_query(subscriptions, descriptions, query, tenant_mode, shortlist);
    choose_with_app(load_in_background(azure, initial_load), app)
}

fn choose(
    azure: AzureCli,
    refresh: bool,
    tenant_mode: bool,
) -> Result<Option<PickerChoice>, Box<dyn Error>> {
    choose_with_app(
        load_in_background(azure, InitialLoad::Accounts { refresh }),
        App::for_accounts(tenant_mode, refresh),
    )
}

fn choose_with_app(
    loader: AccountLoader,
    app: App,
) -> Result<Option<PickerChoice>, Box<dyn Error>> {
    let mut terminal = ratatui::try_init()?;
    let result = run(&mut terminal, loader, app);
    let restore_result = ratatui::try_restore();

    match (result, restore_result) {
        (Ok(selection), Ok(())) => Ok(selection),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(Box::new(error)),
    }
}

fn load_in_background(azure: AzureCli, initial_load: InitialLoad) -> AccountLoader {
    let (sender, accounts) = mpsc::channel();
    let (request, requests) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let connected = match initial_load {
            InitialLoad::Accounts { refresh } => {
                let cache = Cache::for_azure(azure.executable());
                load_accounts(&azure, cache.as_ref(), refresh, &sender)
            }
            InitialLoad::TenantMetadata => sender
                .send(LoadedAccounts::Tenants(
                    azure.list_tenants().unwrap_or_default(),
                ))
                .is_ok(),
            InitialLoad::Ready => true,
        };
        if !connected {
            return;
        }
        for () in requests {
            let cache = Cache::for_azure(azure.executable());
            if !load_accounts(&azure, cache.as_ref(), true, &sender) {
                break;
            }
        }
    });
    AccountLoader {
        accounts,
        refresh: request,
    }
}

fn load_accounts(
    azure: &AzureCli,
    cache: Option<&Cache>,
    refresh: bool,
    sender: &Sender<LoadedAccounts>,
) -> bool {
    if refresh && sender.send(LoadedAccounts::RefreshStarted).is_err() {
        return false;
    }
    let mut previous_descriptions = Vec::new();
    if !refresh && let Some(snapshot) = cache.and_then(Cache::load) {
        previous_descriptions.clone_from(&snapshot.descriptions);
        if sender
            .send(LoadedAccounts::Cached(
                snapshot.subscriptions,
                snapshot.descriptions,
            ))
            .is_err()
        {
            return false;
        }
    }
    thread::scope(|scope| {
        // Overlap read-only tenant metadata discovery with `az account list`.
        // Refresh loads wait for `az account list --refresh` before reading tenants.
        let tenants = (!refresh).then(|| scope.spawn(|| azure.list_tenants()));
        let subscriptions: Arc<Vec<Subscription>> = match azure.list_subscriptions(refresh) {
            Ok(subscriptions) => subscriptions.into(),
            Err(error) => {
                return sender
                    .send(LoadedAccounts::Failed(error.to_string()))
                    .is_ok();
            }
        };
        // Publish subscriptions before waiting for tenant metadata, only writing the
        // cache while the picker is still listening so a quick switch is not overwritten.
        if sender
            .send(LoadedAccounts::Subscriptions(Arc::clone(&subscriptions)))
            .is_err()
        {
            return false;
        }
        if let Some(cache) = cache {
            let _ = cache.save(&subscriptions, &previous_descriptions);
        }
        let descriptions = match tenants {
            Some(handle) => handle
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
            None => azure.list_tenants(),
        }
        .unwrap_or_default();
        if sender
            .send(LoadedAccounts::Tenants(descriptions.clone()))
            .is_err()
        {
            return false;
        }
        if let Some(cache) = cache {
            let _ = cache.save(&subscriptions, &descriptions);
        }
        true
    })
}

fn poll_timeout(app: &App) -> Duration {
    if app.is_loading() && !app.has_accounts {
        Duration::from_millis(5)
    } else {
        Duration::from_millis(50)
    }
}

fn run(
    terminal: &mut DefaultTerminal,
    loader: AccountLoader,
    mut app: App,
) -> Result<Option<PickerChoice>, Box<dyn Error>> {
    let mut dirty = true;
    loop {
        let outcome = app.receive_accounts(&loader.accounts);
        dirty |= outcome.changed;
        if outcome.action == Some(Action::Select) {
            return Ok(app.choice());
        }
        if dirty {
            terminal.draw(|frame| render(frame, &mut app))?;
            dirty = false;
        }

        if event::poll(poll_timeout(&app))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    dirty = true;
                    if let Some(action) = app.handle_key(key) {
                        match action {
                            Action::Cancel => return Ok(None),
                            Action::Select => return Ok(app.choice()),
                            Action::Refresh => {
                                if loader.refresh.try_send(()).is_err() {
                                    app.load_state = LoadState::Idle;
                                    app.load_error =
                                        Some("subscription loader stopped unexpectedly".to_owned());
                                }
                            }
                        }
                    }
                }
                Event::Paste(text) => {
                    app.append_query(&text);
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoadState {
    Idle,
    LoadingSubscriptions,
    /// `Ctrl+R` queued a server refresh behind an in-flight load; superseded
    /// messages are ignored until `RefreshStarted` arrives.
    QueuedRefresh,
    /// A server refresh's `az account list --refresh` has not returned yet.
    /// Azure CLI writes its stale active subscription back when it finishes,
    /// so switching must wait for it.
    RefreshingSubscriptions,
    LoadingTenants {
        refreshing: bool,
    },
}

#[derive(Debug)]
struct App {
    subscriptions: Arc<Vec<Subscription>>,
    descriptions: Vec<TenantDescription>,
    has_accounts: bool,
    cached: bool,
    user_interacted: bool,
    tenants: Vec<Tenant>,
    filtered: Vec<usize>,
    query: String,
    list_state: ListState,
    load_state: LoadState,
    /// Subscription ID chosen with Enter while a refresh listing is in flight.
    pending_switch: Option<String>,
    load_error: Option<String>,
    tenant_mode: bool,
    tenant_scope: Option<String>,
    scope_active: bool,
    shortlist: Option<Vec<usize>>,
    viewport_rows: usize,
}

impl App {
    fn new(tenant_mode: bool) -> Self {
        Self::for_accounts(tenant_mode, false)
    }

    fn for_accounts(tenant_mode: bool, refresh: bool) -> Self {
        Self {
            subscriptions: Arc::new(Vec::new()),
            descriptions: Vec::new(),
            has_accounts: false,
            cached: false,
            user_interacted: false,
            tenants: Vec::new(),
            filtered: Vec::new(),
            query: String::new(),
            list_state: ListState::default(),
            load_state: if refresh {
                LoadState::RefreshingSubscriptions
            } else {
                LoadState::LoadingSubscriptions
            },
            pending_switch: None,
            load_error: None,
            tenant_mode,
            tenant_scope: None,
            scope_active: true,
            shortlist: None,
            viewport_rows: 10,
        }
    }

    fn from_query(
        subscriptions: Vec<Subscription>,
        descriptions: Option<Vec<TenantDescription>>,
        query: String,
        tenant_mode: bool,
        shortlist: Option<Vec<usize>>,
    ) -> Self {
        let mut app = Self::new(tenant_mode);
        app.scope_active = false;
        app.user_interacted = true;
        app.load_state = if descriptions.is_none() {
            LoadState::LoadingTenants { refreshing: false }
        } else {
            LoadState::Idle
        };
        app.descriptions = descriptions.unwrap_or_default();
        app.query = query;
        app.shortlist = shortlist.map(|mut indices| {
            indices.sort_unstable();
            indices
        });
        app.replace_subscriptions(subscriptions.into());
        app
    }

    fn is_loading(&self) -> bool {
        self.load_state != LoadState::Idle
    }

    fn is_refreshing(&self) -> bool {
        matches!(
            self.load_state,
            LoadState::QueuedRefresh
                | LoadState::RefreshingSubscriptions
                | LoadState::LoadingTenants { refreshing: true }
        )
    }

    fn is_refresh_listing(&self) -> bool {
        matches!(
            self.load_state,
            LoadState::QueuedRefresh | LoadState::RefreshingSubscriptions
        )
    }

    fn receive_accounts(&mut self, receiver: &Receiver<LoadedAccounts>) -> PollOutcome {
        if !self.is_loading() {
            return PollOutcome {
                changed: false,
                action: None,
            };
        }

        let mut changed = false;
        loop {
            match receiver.try_recv() {
                Ok(LoadedAccounts::RefreshStarted) => {
                    self.load_state = LoadState::RefreshingSubscriptions;
                    changed = true;
                }
                // The initial load may finish after Ctrl+R queues a server refresh.
                Ok(_) if self.load_state == LoadState::QueuedRefresh => {}
                Ok(LoadedAccounts::Cached(subscriptions, descriptions)) => {
                    self.descriptions = descriptions;
                    self.replace_subscriptions(subscriptions.into());
                    self.cached = true;
                    changed = true;
                }
                Ok(LoadedAccounts::Subscriptions(subscriptions)) => {
                    let refreshing = self.is_refreshing();
                    let was_cached = self.cached;
                    self.cached = false;
                    self.replace_subscriptions_from_source(subscriptions, was_cached);
                    self.load_state = LoadState::LoadingTenants { refreshing };
                    changed = true;
                    let switch = self.take_pending_switch();
                    if switch.is_some() {
                        return PollOutcome {
                            changed,
                            action: switch,
                        };
                    }
                }
                Ok(LoadedAccounts::Tenants(descriptions)) => {
                    self.descriptions = descriptions;
                    self.replace_subscriptions(Arc::clone(&self.subscriptions));
                    self.load_state = LoadState::Idle;
                    changed = true;
                    break;
                }
                // The refreshing Azure CLI process has exited, so it can no longer
                // overwrite the context; Azure CLI validates the ID when switching.
                Ok(LoadedAccounts::Failed(error)) => {
                    self.load_state = LoadState::Idle;
                    self.load_error = Some(error);
                    return PollOutcome {
                        changed: true,
                        action: self.take_pending_switch(),
                    };
                }
                Err(TryRecvError::Disconnected) => {
                    self.load_state = LoadState::Idle;
                    self.pending_switch = None;
                    self.load_error = Some("subscription loader stopped unexpectedly".to_owned());
                    changed = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        PollOutcome {
            changed,
            action: None,
        }
    }

    /// Completes a deferred Enter if its subscription is still highlighted.
    fn take_pending_switch(&mut self) -> Option<Action> {
        let id = self.pending_switch.take()?;
        self.selected()
            .is_some_and(|subscription| subscription.id == id)
            .then_some(Action::Select)
    }

    fn replace_subscriptions(&mut self, subscriptions: Arc<Vec<Subscription>>) {
        self.replace_subscriptions_from_source(subscriptions, false);
    }

    fn replace_subscriptions_from_source(
        &mut self,
        subscriptions: Arc<Vec<Subscription>>,
        replacing_cached_snapshot: bool,
    ) {
        let selected_index = self.selected_index();
        let previous = std::mem::replace(&mut self.subscriptions, subscriptions);
        let selected_id = selected_index
            .and_then(|index| previous.get(index))
            .map(|subscription| subscription.id.as_str());
        let previous_tenants = std::mem::replace(
            &mut self.tenants,
            tenants_from_subscriptions(&self.subscriptions, &self.descriptions),
        );
        let selected_tenant_id = self
            .list_state
            .selected()
            .and_then(|selected| self.filtered.get(selected))
            .and_then(|&index| previous_tenants.get(index))
            .map(|tenant| tenant.id.as_str());
        self.refresh_filter();
        if self.has_accounts {
            let selected = if self.tenant_mode {
                selected_tenant_id
                    .and_then(|id| {
                        self.filtered
                            .iter()
                            .position(|&index| self.tenants[index].id.eq_ignore_ascii_case(id))
                    })
                    .or_else(|| {
                        (replacing_cached_snapshot
                            && !self.user_interacted
                            && !self.filtered.is_empty())
                        .then_some(0)
                    })
            } else {
                selected_id
                    .and_then(|id| {
                        self.filtered
                            .iter()
                            .position(|&index| self.subscriptions[index].id == id)
                    })
                    .or_else(|| {
                        (replacing_cached_snapshot
                            && !self.user_interacted
                            && !self.filtered.is_empty())
                        .then_some(0)
                    })
            };
            self.list_state.select(selected);
        }
        self.has_accounts = true;
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        // Any key other than Enter abandons a deferred switch.
        self.pending_switch = None;
        // Windows reports AltGr as Ctrl+Alt with the produced character, and
        // that cannot be told apart from a literal Ctrl+Alt chord, so keep it
        // searchable rather than treating it as an Alt or Ctrl shortcut.
        if let KeyCode::Char(character) = key.code
            && key
                .modifiers
                .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && !character.is_control()
        {
            self.user_interacted = true;
            self.query.push(character);
            self.refresh_filter();
            return None;
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Char('j') => {
                    self.user_interacted = true;
                    self.next();
                    return None;
                }
                KeyCode::Char('k') => {
                    self.user_interacted = true;
                    self.previous();
                    return None;
                }
                KeyCode::Backspace => {
                    self.user_interacted = true;
                    self.delete_word();
                    return None;
                }
                _ => {}
            }
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('c') => Some(Action::Cancel),
                KeyCode::Char('r') if self.shortlist.is_none() && !self.is_refreshing() => {
                    self.load_state = LoadState::QueuedRefresh;
                    self.load_error = None;
                    Some(Action::Refresh)
                }
                KeyCode::Char('t') if self.shortlist.is_none() => {
                    self.user_interacted = true;
                    self.tenant_mode = !self.tenant_mode;
                    self.query.clear();
                    self.refresh_filter();
                    None
                }
                KeyCode::Char('a') if self.shortlist.is_none() && !self.tenant_mode => {
                    self.user_interacted = true;
                    self.toggle_all_tenants();
                    None
                }
                KeyCode::Char('b') if self.shortlist.is_some() => {
                    self.user_interacted = true;
                    let selected = self
                        .list_state
                        .selected()
                        .and_then(|selected| self.filtered.get(selected))
                        .copied();
                    self.shortlist = None;
                    self.query.clear();
                    self.refresh_filter();
                    if let Some(index) = selected {
                        self.list_state.select(
                            self.filtered
                                .iter()
                                .position(|&candidate| candidate == index),
                        );
                    }
                    None
                }
                KeyCode::Char('u') => {
                    self.user_interacted = true;
                    self.query.clear();
                    self.refresh_filter();
                    None
                }
                KeyCode::Char('w') => {
                    self.user_interacted = true;
                    self.delete_word();
                    None
                }
                KeyCode::Char('n') => {
                    self.user_interacted = true;
                    self.next();
                    None
                }
                KeyCode::Char('p') => {
                    self.user_interacted = true;
                    self.previous();
                    None
                }
                _ => None,
            };
        }

        match key.code {
            KeyCode::Esc => Some(Action::Cancel),
            KeyCode::Enter if self.selected().is_some() => {
                if self.tenant_mode && self.shortlist.is_none() {
                    self.user_interacted = true;
                    self.tenant_scope = Some(self.selected()?.tenant_id.trim().to_owned());
                    self.scope_active = true;
                    self.tenant_mode = false;
                    self.query.clear();
                    self.refresh_filter();
                    None
                } else if self.is_refresh_listing() {
                    self.pending_switch =
                        self.selected().map(|subscription| subscription.id.clone());
                    None
                } else {
                    Some(Action::Select)
                }
            }
            KeyCode::Up => {
                self.user_interacted = true;
                self.previous();
                None
            }
            KeyCode::Down => {
                self.user_interacted = true;
                self.next();
                None
            }
            KeyCode::PageUp => {
                self.user_interacted = true;
                self.page_up();
                None
            }
            KeyCode::PageDown => {
                self.user_interacted = true;
                self.page_down();
                None
            }
            KeyCode::Home => {
                self.user_interacted = true;
                self.select_first();
                None
            }
            KeyCode::End => {
                self.user_interacted = true;
                self.select_last();
                None
            }
            KeyCode::Backspace => {
                self.user_interacted = true;
                self.query.pop();
                self.refresh_filter();
                None
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.user_interacted = true;
                self.query.push(character);
                self.refresh_filter();
                None
            }
            _ => None,
        }
    }

    fn append_query(&mut self, text: &str) {
        self.pending_switch = None;
        self.user_interacted = true;
        self.query
            .extend(text.chars().filter(|character| !character.is_control()));
        self.refresh_filter();
    }

    fn scoped_tenant_id(&self) -> Option<&str> {
        if !self.scope_active {
            return None;
        }
        self.tenant_scope.as_deref().or_else(|| {
            self.tenants
                .iter()
                .find(|tenant| tenant.is_current)
                .map(|tenant| tenant.id.as_str())
        })
    }

    fn refresh_filter(&mut self) {
        self.filtered = if self.tenant_mode {
            ranked_tenant_indices(&self.query, &self.tenants)
        } else {
            let mut indices = ranked_indices(&self.query, &self.subscriptions);
            if let Some(tenant_id) = self.scoped_tenant_id() {
                indices.retain(|&index| {
                    self.subscriptions[index]
                        .tenant_id
                        .trim()
                        .eq_ignore_ascii_case(tenant_id)
                });
            }
            indices
        };
        if let Some(shortlist) = &self.shortlist {
            self.filtered
                .retain(|index| shortlist.binary_search(index).is_ok());
        }
        self.list_state
            .select((!self.filtered.is_empty()).then_some(0));
    }

    fn selected(&self) -> Option<&Subscription> {
        self.subscriptions.get(self.selected_index()?)
    }

    fn choice(&self) -> Option<PickerChoice> {
        let selected = self.selected()?.clone();
        let previous_active_id = active_subscription_id(&self.subscriptions).map(str::to_owned);
        Some(PickerChoice {
            selected,
            previous_active_id,
            from_cache: self.cached,
        })
    }

    fn selected_index(&self) -> Option<usize> {
        self.list_state
            .selected()
            .and_then(|selected| self.filtered.get(selected))
            .map(|&index| {
                if self.tenant_mode {
                    self.tenants[index].subscription_index
                } else {
                    index
                }
            })
    }

    fn next(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        let next = self
            .list_state
            .selected()
            .map_or(0, |selected| (selected + 1) % self.filtered.len());
        self.list_state.select(Some(next));
    }

    fn previous(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        let previous = self.list_state.selected().map_or(0, |selected| {
            if selected == 0 {
                self.filtered.len() - 1
            } else {
                selected - 1
            }
        });
        self.list_state.select(Some(previous));
    }

    fn page_down(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        let step = self.viewport_rows.max(1);
        let last = self.filtered.len() - 1;
        let next = self
            .list_state
            .selected()
            .map_or(0, |selected| selected.saturating_add(step).min(last));
        self.list_state.select(Some(next));
    }

    fn page_up(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        let step = self.viewport_rows.max(1);
        let previous = self
            .list_state
            .selected()
            .map_or(0, |selected| selected.saturating_sub(step));
        self.list_state.select(Some(previous));
    }

    fn delete_word(&mut self) {
        let trimmed_end = self.query.trim_end_matches(char::is_whitespace).len();
        let word_start = self.query[..trimmed_end]
            .rfind(char::is_whitespace)
            .map_or(0, |pos| {
                pos + self.query[pos..].chars().next().map_or(0, char::len_utf8)
            });
        if word_start < self.query.len() {
            self.query.truncate(word_start);
            self.refresh_filter();
        }
    }

    fn toggle_all_tenants(&mut self) {
        let selected_id = self.selected().map(|sub| sub.id.clone());
        self.scope_active = !self.scope_active;
        self.refresh_filter();
        if let Some(id) = selected_id {
            self.list_state.select(
                self.filtered
                    .iter()
                    .position(|&index| self.subscriptions[index].id == id),
            );
            if self.list_state.selected().is_none() && !self.filtered.is_empty() {
                self.list_state.select(Some(0));
            }
        }
    }

    fn select_first(&mut self) {
        self.list_state
            .select((!self.filtered.is_empty()).then_some(0));
    }

    fn select_last(&mut self) {
        self.list_state.select(self.filtered.len().checked_sub(1));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Cancel,
    Select,
    Refresh,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PollOutcome {
    changed: bool,
    action: Option<Action>,
}

fn render(frame: &mut Frame, app: &mut App) {
    let [search_area, list_area, footer_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_search(frame, app, search_area);
    render_list(frame, app, list_area);
    render_footer(frame, app, footer_area);
}

fn render_search(frame: &mut Frame, app: &App, area: Rect) {
    let max_width = area.width.saturating_sub(2) as usize;
    let visible_query = trailing_width(&app.query, max_width);
    let query_width = visible_query
        .chars()
        .map(|character| character.width().unwrap_or(0))
        .sum::<usize>();
    let title = if app.tenant_mode {
        " Search tenants "
    } else {
        " Search subscriptions "
    };
    let search = Paragraph::new(visible_query.as_str()).block(
        Block::new()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Cyan))
            .title(title),
    );
    frame.render_widget(search, area);

    if area.width > 2 {
        frame.set_cursor_position(Position::new(
            area.x + 1 + query_width.min(max_width) as u16,
            area.y + 1,
        ));
    }
}

fn current_tenant_label(app: &App) -> String {
    app.tenants
        .iter()
        .find(|tenant| tenant.is_current)
        .map_or_else(
            || "unknown".to_owned(),
            |tenant| {
                if tenant.name.is_empty() {
                    tenant.id.clone()
                } else {
                    format!("{} ({})", tenant.name, tenant.id)
                }
            },
        )
}

fn render_list(frame: &mut Frame, app: &mut App, area: Rect) {
    let tenant_scope = app.scoped_tenant_id().map(str::to_owned);
    let show_tenant_column = !app.tenant_mode && tenant_scope.is_none() && app.tenants.len() > 1;
    let list_name = if app.tenant_mode {
        "Tenants".to_owned()
    } else if let Some(id) = tenant_scope.as_deref() {
        let label = app
            .tenants
            .iter()
            .find(|tenant| tenant.id.eq_ignore_ascii_case(id))
            .map_or_else(|| id.to_owned(), Tenant::label);
        format!("Subscriptions in {label}")
    } else if app.shortlist.is_none() && app.tenants.len() > 1 {
        "Subscriptions (all tenants)".to_owned()
    } else {
        "Subscriptions".to_owned()
    };
    let title = if app.is_loading() {
        format!(
            " {} · {} ",
            list_name,
            if app.is_refreshing() && app.cached {
                "cached · refreshing Azure…"
            } else if app.is_refreshing() {
                "refreshing Azure…"
            } else if app.cached {
                "cached · updating…"
            } else if app.has_accounts {
                "loading tenant names…"
            } else {
                "loading Azure CLI…"
            }
        )
    } else if let Some(error) = &app.load_error {
        let error = format_single_line(error);
        format!(
            " {}Azure CLI error · {error} ",
            if app.cached { "cached · " } else { "" }
        )
    } else {
        let current_tenant = current_tenant_label(app);
        let total = if app.tenant_mode {
            app.tenants.len()
        } else if let Some(id) = tenant_scope.as_deref() {
            app.tenants
                .iter()
                .find(|tenant| tenant.id.eq_ignore_ascii_case(id))
                .map_or(0, |tenant| tenant.subscription_count)
        } else {
            app.subscriptions.len()
        };
        format!(
            " {} · {} of {} · current tenant {} ",
            list_name,
            app.filtered.len(),
            total,
            current_tenant
        )
    };

    let item_height = if app.tenant_mode { 2usize } else { 1usize };
    let inner_height = area.height.saturating_sub(1) as usize;
    let visible_capacity = (inner_height / item_height).max(1);
    app.viewport_rows = visible_capacity;

    let total_filtered = app.filtered.len();
    let mut offset = app
        .list_state
        .offset()
        .min(total_filtered.saturating_sub(1));
    if let Some(selected) = app.list_state.selected() {
        if selected < offset {
            offset = selected;
        } else if selected >= offset + visible_capacity {
            offset = selected + 1 - visible_capacity;
        }
    } else {
        offset = 0;
    }
    *app.list_state.offset_mut() = offset;

    let end = (offset + visible_capacity).min(total_filtered);
    let visible_slice = &app.filtered[offset..end];
    let name_needles = highlight_name_needles(&app.query);
    let exact_needles = highlight_exact_needles(&app.query);

    let items = if app.tenant_mode {
        visible_slice
            .iter()
            .filter_map(|&index| app.tenants.get(index))
            .map(|tenant| {
                let marker = if tenant.is_current { "● " } else { "  " };
                let marker_style = if tenant.is_current {
                    Style::new().fg(Color::Green)
                } else {
                    Style::new()
                };
                let id_style = if tenant.is_current {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                };
                let label = tenant.label();
                let mut top_spans = Vec::with_capacity(4);
                top_spans.push(Span::styled(marker, marker_style));
                push_highlighted_spans(&mut top_spans, &label, id_style, &name_needles);

                let mut bottom_spans = Vec::with_capacity(4);
                let muted = Style::new().fg(Color::DarkGray);
                bottom_spans.push(Span::styled("  ", muted));
                push_highlighted_spans(&mut bottom_spans, &tenant.id, muted, &exact_needles);
                bottom_spans.push(Span::styled(
                    format!(" · {} subscription(s)", tenant.subscription_count),
                    muted,
                ));

                ListItem::new(vec![Line::from(top_spans), Line::from(bottom_spans)])
            })
            .collect::<Vec<_>>()
    } else {
        visible_slice
            .iter()
            .filter_map(|&index| app.subscriptions.get(index))
            .map(|subscription| {
                let marker = if subscription.is_default {
                    "● "
                } else {
                    "  "
                };
                let marker_style = if subscription.is_default {
                    Style::new().fg(Color::Green)
                } else {
                    Style::new()
                };
                let name_style = if subscription.is_default {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                };
                let muted = Style::new().fg(Color::DarkGray);
                let mut spans = Vec::with_capacity(6);
                spans.push(Span::styled(marker, marker_style));
                push_highlighted_spans(&mut spans, &subscription.name, name_style, &name_needles);
                spans.push(Span::styled("  ", muted));
                push_highlighted_spans(&mut spans, &subscription.id, muted, &exact_needles);
                if show_tenant_column {
                    let tenant_id = subscription.tenant_id.trim();
                    if !tenant_id.is_empty() {
                        let tenant_label = app
                            .tenants
                            .iter()
                            .find(|t| t.id.eq_ignore_ascii_case(tenant_id))
                            .map_or_else(|| tenant_id.to_owned(), Tenant::label);
                        spans.push(Span::styled(" · ", muted));
                        spans.push(Span::styled(tenant_label, muted));
                    }
                }
                ListItem::new(Line::from(spans))
            })
            .collect::<Vec<_>>()
    };

    let mut view_state = ListState::default();
    view_state.select(
        app.list_state
            .selected()
            .and_then(|sel| sel.checked_sub(offset))
            .filter(|&rel| rel < items.len()),
    );

    let list = List::new(items)
        .block(
            Block::new()
                .borders(Borders::LEFT | Borders::RIGHT)
                .border_style(Style::new().fg(Color::DarkGray))
                .title(title),
        )
        .highlight_symbol("› ")
        .highlight_style(
            Style::new()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, area, &mut view_state);

    if !app.is_loading() && app.load_error.is_none() && app.filtered.is_empty() {
        let message = if app.tenant_mode {
            if app.tenants.is_empty() {
                "No tenants with enabled subscriptions found"
            } else {
                "No matching tenants"
            }
        } else if app.subscriptions.is_empty() {
            "No enabled subscriptions found"
        } else {
            "No matching subscriptions"
        };
        frame.render_widget(
            Paragraph::new(message)
                .centered()
                .style(Style::new().fg(Color::Yellow)),
            area,
        );
    }
}

fn highlight_exact_needles(query: &str) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        Vec::new()
    } else {
        vec![trimmed.to_lowercase()]
    }
}

fn highlight_name_needles(query: &str) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let lower = trimmed.to_lowercase();
    let fragments = name_fragments(&lower);
    if fragments.is_empty() {
        return vec![lower];
    }
    let mut needles = Vec::with_capacity(fragments.len() + 1);
    needles.push(lower.clone());
    for fragment in fragments {
        if !needles.iter().any(|existing| existing == fragment) {
            needles.push(fragment.to_owned());
        }
    }
    needles
}

fn push_highlighted_spans<'a>(
    spans: &mut Vec<Span<'a>>,
    text: &str,
    base_style: Style,
    needles: &[String],
) {
    if needles.is_empty() || text.is_empty() {
        spans.push(Span::styled(text.to_owned(), base_style));
        return;
    }
    let ranges = match_byte_ranges(text, needles);
    if ranges.is_empty() {
        spans.push(Span::styled(text.to_owned(), base_style));
        return;
    }
    let highlight_style = base_style
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let mut cursor = 0;
    for (start, end) in ranges {
        if cursor < start {
            spans.push(Span::styled(text[cursor..start].to_owned(), base_style));
        }
        spans.push(Span::styled(text[start..end].to_owned(), highlight_style));
        cursor = end;
    }
    if cursor < text.len() {
        spans.push(Span::styled(text[cursor..].to_owned(), base_style));
    }
}

fn match_byte_ranges(text: &str, needles: &[String]) -> Vec<(usize, usize)> {
    let mut lower = String::with_capacity(text.len());
    let mut lower_to_orig = Vec::with_capacity(text.len() + 1);
    for (byte_idx, ch) in text.char_indices() {
        for lc in ch.to_lowercase() {
            let start = lower.len();
            lower.push(lc);
            for _ in start..lower.len() {
                lower_to_orig.push(byte_idx);
            }
        }
    }
    lower_to_orig.push(text.len());

    let map_range = |l_start: usize, l_end: usize| -> Option<(usize, usize)> {
        let orig_start = *lower_to_orig.get(l_start)?;
        let last_orig_char_start = *lower_to_orig.get(l_end.checked_sub(1)?)?;
        let orig_end = last_orig_char_start
            + text[last_orig_char_start..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        Some((orig_start, orig_end))
    };

    if let Some(first) = needles.first()
        && needles.len() > 1
        && let Some(pos) = lower.find(first.as_str())
        && let Some(range) = map_range(pos, pos + first.len())
    {
        return vec![range];
    }
    let active_needles = if needles.len() > 1 {
        &needles[1..]
    } else {
        needles
    };
    let mut ranges = Vec::new();
    for needle in active_needles {
        if needle.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(rel) = lower[from..].find(needle.as_str()) {
            let l_start = from + rel;
            let l_end = l_start + needle.len();
            if let Some(range) = map_range(l_start, l_end) {
                ranges.push(range);
            }
            from = l_end;
        }
    }
    merge_ranges(ranges)
}

fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.len() <= 1 {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(start, _)| start);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    if let Some(subscription) = app.pending_switch.as_ref().and(app.selected()) {
        let status = format!(
            " Waiting for Azure refresh to switch to {} · Esc cancel ",
            subscription.name
        );
        frame.render_widget(
            Paragraph::new(status).style(Style::new().fg(Color::Yellow)),
            area,
        );
        return;
    }
    if app.shortlist.is_some() {
        let status = format!(
            " Shortlist · {} · Ctrl+B full picker · Esc cancel ",
            if app.selected().is_some() {
                "Enter switch"
            } else {
                "Type to search"
            }
        );
        frame.render_widget(
            Paragraph::new(status).style(Style::new().fg(Color::DarkGray)),
            area,
        );
        return;
    }
    let current_tenant = current_tenant_label(app);
    let scope_hint = if !app.tenant_mode && app.tenants.len() > 1 {
        if app.scoped_tenant_id().is_some() {
            " · Ctrl+A all tenants".to_owned()
        } else if let Some(scoped_id) = app.tenant_scope.as_deref() {
            let label = app
                .tenants
                .iter()
                .find(|tenant| tenant.id.eq_ignore_ascii_case(scoped_id))
                .map_or_else(|| scoped_id.to_owned(), Tenant::label);
            format!(" · Ctrl+A {label}")
        } else {
            " · Ctrl+A current tenant".to_owned()
        }
    } else {
        String::new()
    };
    let status = if app.selected().is_some() {
        format!(
            " Enter {} · Ctrl+R refresh · Ctrl+T {}{} · Esc cancel · current tenant {} ",
            if app.tenant_mode {
                "subscriptions"
            } else {
                "switch"
            },
            if app.tenant_mode {
                "subscriptions"
            } else {
                "tenants"
            },
            scope_hint,
            current_tenant
        )
    } else {
        format!(
            " Type to search · Ctrl+R refresh · Ctrl+T {}{} · Esc cancel · current tenant {} ",
            if app.tenant_mode {
                "subscriptions"
            } else {
                "tenants"
            },
            scope_hint,
            current_tenant
        )
    };
    frame.render_widget(
        Paragraph::new(status).style(Style::new().fg(Color::DarkGray)),
        area,
    );
}

fn trailing_width(text: &str, max_width: usize) -> String {
    let mut width = 0;
    let mut reversed = Vec::new();

    for character in text.chars().rev() {
        let character_width = character.width().unwrap_or(0);
        if width + character_width > max_width {
            break;
        }
        width += character_width;
        reversed.push(character);
    }

    reversed.into_iter().rev().collect()
}

fn format_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut words = line
            .split(|character: char| character.is_whitespace() || character.is_control())
            .filter(|word| !word.is_empty());
        let Some(first) = words.next() else {
            continue;
        };
        if !out.is_empty() {
            out.push_str(" — ");
        }
        out.push_str(first);
        for word in words {
            out.push(' ');
            out.push_str(word);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        Action, App, LoadState, LoadedAccounts, PollOutcome, poll_timeout, render, trailing_width,
    };
    use crate::{
        azure::AzureCli,
        model::{Subscription, TenantDescription, tenants_from_subscriptions},
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn subscriptions() -> Vec<Subscription> {
        ["Finance", "HR Production", "HR Development"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| Subscription {
                id: index.to_string(),
                name: name.to_owned(),
                tenant_id: "tenant".to_owned(),
                is_default: index == 0,
            })
            .collect()
    }

    fn loaded_app() -> App {
        let mut app = App::new(false);
        app.load_state = LoadState::Idle;
        app.replace_subscriptions(subscriptions().into());
        app
    }

    fn tenant_query_app(query: &str, shortlist: Option<Vec<usize>>) -> App {
        let subscriptions = serde_json::from_str(
            r#"[{"id":"a-first","name":"Production First","tenantId":"tenant-z"},
                {"id":"a-current","name":"Production Current","tenantId":"tenant-z","isDefault":true},
                {"id":"b-first","name":"Development First","tenantId":"tenant-a"},
                {"id":"b-last","name":"Development Last","tenantId":"tenant-a"},
                {"id":"outside","name":"Other","tenantId":"tenant-other"}]"#,
        )
        .unwrap();
        let descriptions = serde_json::from_str(
            r#"[{"tenantId":"tenant-z","displayName":"North Production","defaultDomain":null},
                {"tenantId":"tenant-a","displayName":null,"defaultDomain":"development.example"},
                {"tenantId":"tenant-a","displayName":"North Development"},
                {"tenantId":"tenant-other","displayName":"Alpha Outside"}]"#,
        )
        .unwrap();
        App::from_query(
            subscriptions,
            Some(descriptions),
            query.to_owned(),
            true,
            shortlist,
        )
    }

    #[test]
    fn direct_query_recovery_keeps_cross_tenant_choices_available() {
        for shortlist in [None, Some(vec![1, 2])] {
            let subscriptions = serde_json::from_str(
                r#"[{"id":"a","name":"Finance","tenantId":"tenant-a","isDefault":true},
                    {"id":"b","name":"Payments Development","tenantId":"tenant-b"},
                    {"id":"c","name":"Payments Production","tenantId":"tenant-c"}]"#,
            )
            .unwrap();
            let mut app = App::from_query(
                subscriptions,
                Some(vec![]),
                "payments".to_owned(),
                false,
                shortlist,
            );
            assert_eq!(app.filtered, vec![1, 2]);
            app.next();
            assert_eq!(app.selected().unwrap().id, "c");
            app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
            assert_eq!(app.selected().unwrap().id, "c");
            assert_eq!(
                app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Some(Action::Select)
            );
        }
    }

    #[test]
    fn shortlist_never_exposes_lower_matches_or_outsiders_after_clearing() {
        let mut subscriptions = subscriptions();
        subscriptions.push(Subscription {
            id: "lower".to_owned(),
            name: "Archive HR".to_owned(),
            tenant_id: "tenant".to_owned(),
            is_default: false,
        });
        let mut app = App::from_query(
            subscriptions,
            None,
            "hr".to_owned(),
            false,
            Some(vec![2, 1]),
        );
        assert_eq!(app.filtered, vec![2, 1]);

        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.query.is_empty());
        assert_eq!(app.filtered, vec![2, 1]);
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.selected().unwrap().id, "1");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.selected().unwrap().id, "2");
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        app.receive_accounts(&receiver);
        assert!(!app.is_loading());
        assert_eq!(app.filtered, vec![2, 1]);
        assert_eq!(app.selected().unwrap().id, "2");
        app.append_query("Finance");
        assert!(app.selected().is_none());
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(app.selected().is_none());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.append_query("Production");
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
    }

    #[test]
    fn shortlist_ignores_refresh_and_mode_toggle_but_still_cancels() {
        for tenant_mode in [false, true] {
            let mut app = App::from_query(
                subscriptions(),
                Some(vec![]),
                String::new(),
                tenant_mode,
                Some(vec![0]),
            );
            for key in ['r', 't', 'r'] {
                assert_eq!(
                    app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)),
                    None
                );
            }
            assert!(!app.is_loading());
            assert!(!app.is_refreshing());
            assert_eq!(app.tenant_mode, tenant_mode);
            assert_eq!(app.selected().unwrap().id, "0");
            assert_eq!(
                app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                Some(Action::Cancel)
            );
            assert_eq!(
                app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                Some(Action::Cancel)
            );
        }
    }

    #[test]
    fn leaving_subscription_shortlist_preserves_id_and_restores_controls() {
        let mut app = App::from_query(
            subscriptions(),
            Some(vec![]),
            "hr".to_owned(),
            false,
            Some(vec![1, 2]),
        );
        app.next();
        assert_eq!(app.selected().unwrap().id, "1");

        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));

        assert!(app.query.is_empty());
        assert!(!app.tenant_mode);
        assert_eq!(app.filtered.len(), 3);
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Some(Action::Refresh)
        );
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            None
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(app.tenant_mode);
    }

    #[test]
    fn tenant_shortlist_enter_selects_current_or_first_subscription_directly() {
        let mut app = tenant_query_app("north", Some(vec![0, 1]));
        assert_eq!(app.selected().unwrap().id, "a-current");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
        assert!(app.tenant_mode);
        app.next();
        assert_eq!(app.selected().unwrap().id, "b-first");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered.len(), 2);
        app.append_query("outside");
        assert!(app.selected().is_none());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn leaving_tenant_shortlist_preserves_tenant_and_restores_drilldown() {
        let mut app = tenant_query_app("north", Some(vec![0, 1]));
        app.next();
        assert_eq!(app.selected().unwrap().tenant_id, "tenant-a");

        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));

        assert!(app.query.is_empty());
        assert!(app.tenant_mode);
        assert_eq!(app.filtered.len(), 3);
        assert_eq!(app.selected().unwrap().tenant_id, "tenant-a");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert!(!app.tenant_mode);
        assert_eq!(app.filtered.len(), 2);
        app.next();
        assert_eq!(app.selected().unwrap().id, "b-last");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
    }

    #[test]
    fn unmatched_subscription_query_can_be_corrected_before_metadata_arrives() {
        let mut app = App::from_query(subscriptions(), None, "financx".to_owned(), false, None);
        assert!(app.is_loading());
        assert_eq!(app.query, "financx");
        assert!(app.selected().is_none());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert_eq!(app.selected().unwrap().id, "0");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(app.query, "finance");
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        app.receive_accounts(&receiver);
        assert!(!app.is_loading());
        assert_eq!(app.selected().unwrap().id, "0");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered.len(), 3);
    }

    #[test]
    fn unmatched_tenant_query_can_be_corrected_and_drills_down_normally() {
        let mut app = tenant_query_app("north missing", None);
        assert_eq!(app.query, "north missing");
        assert!(app.selected().is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.append_query("development");
        assert_eq!(app.selected().unwrap().tenant_id, "tenant-a");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert!(!app.tenant_mode);
        assert_eq!(app.filtered.len(), 2);
        app.next();
        assert_eq!(app.selected().unwrap().id, "b-last");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
    }

    #[test]
    fn typed_characters_filter_without_an_input_mode() {
        let mut app = loaded_app();

        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));

        assert_eq!(app.query, "hr");
        assert_eq!(app.filtered.len(), 2);
        assert_eq!(app.selected().unwrap().name, "HR Development");
    }

    #[test]
    fn enter_selects_and_escape_cancels() {
        let mut app = loaded_app();

        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Action::Cancel)
        );
    }

    #[test]
    fn ctrl_r_starts_loading_without_changing_search_or_switch_target() {
        let mut app = loaded_app();
        app.append_query("hr");
        app.next();
        app.load_error = Some("previous listing failed".to_owned());

        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

        assert!(app.is_loading());
        assert!(app.load_error.is_none());
        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            None
        );
    }

    #[test]
    fn requested_refresh_ignores_initial_loader_results() {
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Cached(subscriptions(), vec![]))
            .unwrap();
        app.receive_accounts(&receiver);
        app.append_query("hr");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        sender
            .send(LoadedAccounts::Failed("obsolete load failed".to_owned()))
            .unwrap();
        sender
            .send(LoadedAccounts::Subscriptions(vec![].into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();

        app.receive_accounts(&receiver);

        assert!(app.is_loading());
        assert!(app.load_error.is_none());
        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "2");

        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        app.receive_accounts(&receiver);
        assert!(!app.is_loading());
        assert!(app.load_error.is_none());
        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "2");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Some(Action::Refresh)
        );
    }

    #[test]
    fn failed_refresh_retains_results_and_can_be_requested_again() {
        let mut app = loaded_app();
        app.append_query("hr");
        app.next();
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        sender
            .send(LoadedAccounts::Failed("refresh failed".to_owned()))
            .unwrap();

        app.receive_accounts(&receiver);

        assert!(!app.is_loading());
        assert!(app.load_error.is_some());
        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Some(Action::Refresh)
        );
        assert!(app.is_loading());
        assert!(app.load_error.is_none());
    }

    fn footer(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 6)).unwrap();
        let frame = terminal.draw(|frame| render(frame, app)).unwrap();
        frame.buffer.content()[500..]
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Option<Action> {
        app.handle_key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn enter_during_refresh_listing_switches_after_refreshed_subscriptions() {
        let mut app = loaded_app();
        app.append_query("hr");
        app.next();
        assert_eq!(
            press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL),
            Some(Action::Refresh)
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, None);

        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        assert!(footer(&mut app).contains("Waiting for Azure refresh to switch to HR Production"));
        assert_eq!(app.receive_accounts(&receiver).action, None);

        let mut refreshed = subscriptions();
        refreshed.reverse();
        sender
            .send(LoadedAccounts::Subscriptions(refreshed.into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, Some(Action::Select));
        assert_eq!(app.selected().unwrap().id, "1");
    }

    #[test]
    fn enter_during_queued_refresh_waits_past_superseded_startup_results() {
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Cached(subscriptions(), vec![]))
            .unwrap();
        app.receive_accounts(&receiver);
        assert_eq!(
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE),
            Some(Action::Select)
        );
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);

        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, None);
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, None);
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, Some(Action::Select));
        assert_eq!(app.selected().unwrap().id, "0");
    }

    #[test]
    fn deferred_switch_clears_when_refresh_removes_the_subscription() {
        let mut app = loaded_app();
        app.append_query("hr");
        app.next();
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        let refreshed: Vec<_> = subscriptions()
            .into_iter()
            .filter(|subscription| subscription.id != "1")
            .collect();
        sender
            .send(LoadedAccounts::Subscriptions(refreshed.into()))
            .unwrap();

        assert_eq!(app.receive_accounts(&receiver).action, None);
        assert!(app.selected().is_none());
        assert!(!footer(&mut app).contains("Waiting for Azure refresh"));
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        // Tenant metadata is still loading, but it never delays a switch.
        app.next();
        assert!(app.is_loading());
        assert_eq!(app.selected().unwrap().id, "2");
        assert_eq!(
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE),
            Some(Action::Select)
        );
    }

    #[test]
    fn deferred_switch_is_abandoned_by_cancel_or_further_input() {
        for (code, modifiers) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = loaded_app();
            press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
            assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
            assert_eq!(press(&mut app, code, modifiers), Some(Action::Cancel));
        }

        let mut app = loaded_app();
        app.append_query("hr");
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        app.append_query(" production");
        assert_eq!(app.selected().unwrap().id, "1");
        assert!(!footer(&mut app).contains("Waiting for Azure refresh"));

        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, None);
        assert!(!app.is_loading());
        assert_eq!(app.selected().unwrap().id, "1");
    }

    #[test]
    fn failed_refresh_completes_the_deferred_switch() {
        let mut app = loaded_app();
        app.append_query("hr");
        app.next();
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        app.receive_accounts(&receiver);
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        sender
            .send(LoadedAccounts::Failed("refresh failed".to_owned()))
            .unwrap();

        assert_eq!(app.receive_accounts(&receiver).action, Some(Action::Select));
        assert!(app.load_error.is_some());
        assert_eq!(app.selected().unwrap().id, "1");
    }

    #[test]
    fn navigation_wraps_the_filtered_list() {
        let mut app = loaded_app();
        app.query = "hr".to_owned();
        app.refresh_filter();

        app.previous();
        assert_eq!(app.selected().unwrap().name, "HR Production");
        app.next();
        assert_eq!(app.selected().unwrap().name, "HR Development");
    }

    #[test]
    fn alt_j_and_k_navigate_without_becoming_search_text() {
        let mut app = loaded_app();

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT));
        assert_eq!(app.selected().unwrap().name, "HR Development");
        assert_eq!(app.query, "");

        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT));
        assert_eq!(app.selected().unwrap().name, "Finance");
        assert_eq!(app.query, "");

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.query, "j");
    }

    #[test]
    fn altgr_characters_reported_as_ctrl_alt_become_search_text() {
        let mut app = loaded_app();
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;

        for character in ['ł', '@', 'j'] {
            assert_eq!(
                app.handle_key(KeyEvent::new(KeyCode::Char(character), altgr)),
                None
            );
        }
        assert_eq!(app.query, "ł@j");

        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.query, "");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Cancel)
        );
    }

    #[test]
    fn ctrl_t_switches_to_tenants_and_selects_their_current_subscription() {
        let mut app = loaded_app();
        let subscriptions = std::sync::Arc::make_mut(&mut app.subscriptions);
        subscriptions[1].tenant_id = "other-tenant".to_owned();
        subscriptions[1].is_default = false;
        subscriptions[2].tenant_id = "other-tenant".to_owned();
        app.tenants = tenants_from_subscriptions(&app.subscriptions, &[]);

        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));

        assert!(app.tenant_mode);
        assert_eq!(app.filtered.len(), 2);
        assert_eq!(app.selected().unwrap().tenant_id, "tenant");
        app.next();
        assert_eq!(app.selected().unwrap().tenant_id, "other-tenant");
    }

    #[test]
    fn renders_display_names_for_every_tenant_from_json() {
        let subscriptions: Vec<Subscription> = serde_json::from_str(
            r#"[{"id":"subscription-a","name":"Alpha","tenantId":"tenant-a","isDefault":true},
                {"id":"subscription-b","name":"Beta","tenantId":"tenant-b"}]"#,
        )
        .unwrap();
        let mut descriptions: Vec<TenantDescription> = serde_json::from_str(
            r#"[{"tenantId":"tenant-a","displayName":"Tenant A"},{"tenantId":"tenant-b"}]"#,
        )
        .unwrap();
        let metadata: Vec<TenantDescription> =
            serde_json::from_str(r#"[{"tenantId":"tenant-b","displayName":"Tenant B"},{"tenantId":"tenant-b","defaultDomain":"b.example"}]"#).unwrap();
        AzureCli::merge_tenant_metadata(&mut descriptions, &metadata);
        let mut app = App::new(true);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Cached(subscriptions, vec![]))
            .unwrap();
        app.receive_accounts(&receiver);
        app.next();
        assert_eq!(app.selected().unwrap().id, "subscription-b");
        sender.send(LoadedAccounts::Tenants(descriptions)).unwrap();
        app.receive_accounts(&receiver);
        assert_eq!(app.selected().unwrap().id, "subscription-b");

        let backend = TestBackend::new(100, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let rendered = frame
            .buffer
            .content()
            .iter()
            .fold(String::new(), |mut text, cell| {
                text.push_str(cell.symbol());
                text
            });

        assert!(rendered.contains("Tenant A"));
        assert!(rendered.contains("Tenant B"));
        assert!(rendered.contains("tenant-a"));
        assert!(rendered.contains("tenant-b"));
    }

    #[test]
    fn subscription_picker_defaults_to_the_live_context_tenant() {
        let cached: Vec<Subscription> = serde_json::from_str(
            r#"[{"id":"a","name":"Alpha","tenantId":"tenant-a","isDefault":true},
                {"id":"b","name":"Beta","tenantId":"tenant-b"},
                {"id":"c","name":"Gamma","tenantId":" TENANT-B "}]"#,
        )
        .unwrap();
        let mut descriptions = serde_json::from_str(
            r#"[{"tenantId":"tenant-a","displayName":"Tenant A"},
                {"tenantId":"tenant-b"}]"#,
        )
        .unwrap();
        let metadata: Vec<TenantDescription> = serde_json::from_str(
            r#"[{"tenantId":"tenant-b","displayName":"Tenant B"},
                {"tenantId":"tenant-b","defaultDomain":"b.example"}]"#,
        )
        .unwrap();
        AzureCli::merge_tenant_metadata(&mut descriptions, &metadata);
        let mut live = cached.clone();
        live[0].is_default = false;
        live[1].is_default = true;
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Cached(cached, descriptions.clone()))
            .unwrap();
        app.receive_accounts(&receiver);
        assert_eq!(app.filtered, vec![0]);
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered, vec![0]);

        sender
            .send(LoadedAccounts::Subscriptions(live.into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(descriptions)).unwrap();
        app.receive_accounts(&receiver);
        assert_eq!(app.filtered, vec![1, 2]);
        // Because the user interacted (`Ctrl+T` twice) while on cached `tenant-a`,
        // replacing with live `tenant-b` clears selection rather than jumping to row 0!
        assert!(app.selected().is_none());
        app.next();
        assert_eq!(app.selected().unwrap().id, "b");

        let mut terminal = Terminal::new(TestBackend::new(160, 10)).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let rendered: String = frame
            .buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Subscriptions in Tenant B (b.example) · 2 of 2"));
        assert!(rendered.contains("Beta"));
        assert!(rendered.contains("Gamma"));
        assert!(!rendered.contains("Alpha"));
        app.append_query("Alpha");
        assert!(app.selected().is_none());

        // Conversely, on an untouched startup cached snapshot whose active tenant changed,
        // replacing with the live snapshot highlights row 0 of the live tenant.
        let mut untouched = App::new(false);
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(LoadedAccounts::Cached(
            serde_json::from_str(
                r#"[{"id":"a","name":"Alpha","tenantId":"tenant-a","isDefault":true},
                    {"id":"b","name":"Beta","tenantId":"tenant-b"}]"#,
            )
            .unwrap(),
            vec![],
        ))
        .unwrap();
        untouched.receive_accounts(&rx2);
        assert_eq!(untouched.selected().unwrap().id, "a");
        tx2.send(LoadedAccounts::Subscriptions(
            serde_json::from_str::<Vec<Subscription>>(
                r#"[{"id":"a","name":"Alpha","tenantId":"tenant-a"},
                    {"id":"b","name":"Beta","tenantId":"tenant-b","isDefault":true}]"#,
            )
            .unwrap()
            .into(),
        ))
        .unwrap();
        untouched.receive_accounts(&rx2);
        assert_eq!(untouched.selected().unwrap().id, "b");
    }

    #[test]
    fn tenant_labels_use_names_domains_and_secondary_ids_from_json() {
        let subscriptions: Vec<Subscription> = serde_json::from_str(
            r#"[{"id":"a","name":"Alpha","tenantId":"tenant-a"},
                {"id":"b","name":"Beta","tenantId":"tenant-b"},
                {"id":"c","name":"Gamma","tenantId":"tenant-c"},
                {"id":"d","name":"Delta","tenantId":"tenant-d"}]"#,
        )
        .unwrap();
        let mut descriptions = serde_json::from_str(
            r#"[{"tenantId":"tenant-a","displayName":"  GN Store Nord  ","defaultDomain":null},
                {"tenantId":"tenant-b","displayName":"11111111-2222-3333-4444-555555555555"},
                {"tenantId":"tenant-c","displayName":"  "},
                {"tenantId":"tenant-c","displayName":"Tenant C"}]"#,
        )
        .unwrap();
        let metadata: Vec<TenantDescription> = serde_json::from_str(
            r#"[{"tenantId":"tenant-a","displayName":null,"defaultDomain":null},
                {"tenantId":" TENANT-A ","defaultDomain":" gn.group "},
                {"tenantId":"tenant-b","defaultDomain":"jabra4.onmicrosoft.com"}]"#,
        )
        .unwrap();
        AzureCli::merge_tenant_metadata(&mut descriptions, &metadata);
        let mut app = App::new(true);
        app.descriptions = descriptions;
        app.replace_subscriptions(subscriptions.into());
        app.load_state = LoadState::Idle;
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let lines: Vec<String> = frame
            .buffer
            .content()
            .chunks(100)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        for (label, id) in [
            ("GN Store Nord (gn.group)", "tenant-a"),
            ("jabra4.onmicrosoft.com", "tenant-b"),
            ("Tenant C", "tenant-c"),
        ] {
            let row = lines.iter().position(|line| line.contains(label)).unwrap();
            assert!(!lines[row].contains(id));
            assert!(lines[row + 1].contains(id));
        }
        assert!(lines.iter().any(|line| line.contains("tenant-d")));
        assert!(!lines.iter().any(|line| line.contains("11111111-2222")));
        app.append_query("gn.group");
        assert_eq!(app.selected().unwrap().id, "a");
    }

    #[test]
    fn tenant_enter_opens_only_its_subscriptions_before_selecting() {
        let mut app = loaded_app();
        let mut subscriptions = subscriptions();
        subscriptions[1].tenant_id = " Other-Tenant ".to_owned();
        subscriptions[2].tenant_id = "other-tenant".to_owned();
        app.replace_subscriptions(subscriptions.into());
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.append_query("other");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert!(!app.tenant_mode);
        assert!(app.query.is_empty());
        assert_eq!(app.filtered.len(), 2);
        assert_eq!(app.selected().unwrap().id, "2");
        app.next();
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
        app.append_query("Finance");
        assert!(app.selected().is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(app.tenant_mode);
        assert_eq!(app.filtered.len(), 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered.len(), 2);
        assert_eq!(app.selected().unwrap().tenant_id.trim(), "other-tenant");
    }

    #[test]
    fn scoped_subscription_updates_never_select_a_different_tenant() {
        let mut app = loaded_app();
        let mut initial = subscriptions();
        initial[1].tenant_id = "other".to_owned();
        initial[2].tenant_id = "other".to_owned();
        app.replace_subscriptions(initial.clone().into());
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.append_query("other");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        app.append_query("hr");
        app.next();
        initial.reverse();
        app.replace_subscriptions(initial.clone().into());
        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "1");
        initial.retain(|subscription| subscription.tenant_id != "other");
        app.replace_subscriptions(initial.into());
        assert!(app.selected().is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.filtered.is_empty());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Action::Cancel)
        );
    }

    #[test]
    fn background_updates_preserve_query_and_selected_id() {
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Cached(subscriptions(), vec![]))
            .unwrap();
        app.receive_accounts(&receiver);
        app.append_query("hr");
        app.next();
        assert_eq!(app.selected().unwrap().id, "1");
        let mut updated = subscriptions();
        updated[1].name = "HR Zebra".to_owned();
        updated.reverse();
        sender
            .send(LoadedAccounts::Subscriptions(updated.into()))
            .unwrap();

        app.receive_accounts(&receiver);

        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "1");
    }

    #[test]
    fn removed_selection_requires_explicit_navigation_before_enter() {
        let mut app = loaded_app();
        app.load_state = LoadState::LoadingSubscriptions;
        let (sender, receiver) = std::sync::mpsc::channel();
        let updated: Vec<_> = subscriptions().into_iter().skip(1).collect();
        sender
            .send(LoadedAccounts::Subscriptions(updated.into()))
            .unwrap();

        app.receive_accounts(&receiver);

        assert!(app.selected().is_none());
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        app.receive_accounts(&receiver);
        assert!(app.selected().is_none());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        app.next();
        assert_eq!(app.selected().unwrap().id, "2");
    }

    #[test]
    fn fresh_subscriptions_are_searchable_before_tenant_metadata_arrives() {
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        app.receive_accounts(&receiver);
        app.append_query("hr");
        assert!(app.is_loading());
        assert_eq!(app.selected().unwrap().id, "2");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
    }

    #[test]
    fn failed_revalidation_keeps_cached_selection_available() {
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(LoadedAccounts::Cached(subscriptions(), vec![]))
            .unwrap();
        app.receive_accounts(&receiver);
        app.append_query("hr");
        app.next();
        sender
            .send(LoadedAccounts::Failed("sign in required".to_owned()))
            .unwrap();
        app.receive_accounts(&receiver);
        assert!(!app.is_loading());
        assert!(app.cached);
        assert!(app.load_error.is_some());
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Select)
        );
    }

    #[test]
    fn ctrl_a_toggles_between_scoped_tenant_and_all_tenants() {
        let subscriptions: Vec<Subscription> = serde_json::from_str(
            r#"[{"id":"a","name":"Alpha","tenantId":"tenant-a","isDefault":true},
                {"id":"b","name":"Beta","tenantId":"tenant-b"},
                {"id":"c","name":"Gamma","tenantId":"tenant-b"}]"#,
        )
        .unwrap();
        let descriptions: Vec<TenantDescription> = serde_json::from_str(
            r#"[{"tenantId":"tenant-a","displayName":"Tenant A"},
                {"tenantId":"tenant-b","displayName":"Tenant B"}]"#,
        )
        .unwrap();
        let mut app = App::new(false);
        app.load_state = LoadState::Idle;
        app.descriptions = descriptions;
        app.replace_subscriptions(subscriptions.into());

        assert_eq!(app.filtered, vec![0]);
        assert_eq!(app.selected().unwrap().id, "a");

        // Ctrl+A switches to all tenants and preserves selected subscription "a".
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered, vec![0, 1, 2]);
        assert_eq!(app.selected().unwrap().id, "a");

        let mut terminal = Terminal::new(TestBackend::new(160, 10)).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let rendered: String = frame
            .buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Subscriptions (all tenants) · 3 of 3"));
        assert!(rendered.contains("Tenant A"));
        assert!(rendered.contains("Tenant B"));
        assert!(rendered.contains("Ctrl+A current tenant"));

        // Ctrl+A again restores current-tenant scoping.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered, vec![0]);
        assert_eq!(app.selected().unwrap().id, "a");

        // After drilling into tenant-b via Ctrl+T + Enter, Ctrl+A toggles to all tenants,
        // and pressing Ctrl+A again returns to tenant-b rather than reverting to tenant-a!
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.append_query("Tenant B");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.filtered, vec![1, 2]);
        assert_eq!(app.selected().unwrap().id, "b");
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered, vec![0, 1, 2]);
        assert_eq!(app.selected().unwrap().id, "b");
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let rendered: String = frame
            .buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Ctrl+A Tenant B"));
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered, vec![1, 2]);
        assert_eq!(app.selected().unwrap().id, "b");
    }

    #[test]
    fn page_navigation_and_word_deletion_shortcuts_work() {
        let subscriptions: Vec<Subscription> = (0..25)
            .map(|i| Subscription {
                id: format!("id-{i:02}"),
                name: format!("Sub {i:02}"),
                tenant_id: "tenant".to_owned(),
                is_default: i == 0,
            })
            .collect();
        let mut app = App::new(false);
        app.load_state = LoadState::Idle;
        app.replace_subscriptions(subscriptions.into());

        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.list_state.selected(), Some(10));
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.list_state.selected(), Some(20));
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.list_state.selected(), Some(24));
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.list_state.selected(), Some(14));
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.list_state.selected(), Some(4));
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.list_state.selected(), Some(0));

        app.append_query("payments platform  prod ");
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.query, "payments platform  ");
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.query, "payments ");
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.query, "");
    }

    #[test]
    fn renders_match_highlights_on_visible_rows() {
        let mut app = loaded_app();
        // Contiguous match ("hr prod" in "HR Production") highlights the full span including space.
        app.append_query("hr prod");
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let row_cells = &frame.buffer.content()[320..400];
        let highlighted_chars: String = row_cells
            .iter()
            .filter(|cell| cell.modifier.contains(ratatui::style::Modifier::UNDERLINED))
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(highlighted_chars, "HR Prod");

        // Separated out-of-order fragments ("prod hr") highlight each matched fragment.
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.append_query("prod hr");
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let row_cells = &frame.buffer.content()[320..400];
        let highlighted_chars: String = row_cells
            .iter()
            .filter(|cell| cell.modifier.contains(ratatui::style::Modifier::UNDERLINED))
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(highlighted_chars, "HRProd");

        // Multi-fragment queries highlight fragments in subscription names, NOT in GUIDs or tenant labels.
        let mut multi_app = App::new(false);
        multi_app.load_state = LoadState::Idle;
        multi_app.scope_active = false;
        multi_app.descriptions =
            serde_json::from_str(r#"[{"tenantId":"tenant-a","displayName":"Alpha Org"}]"#).unwrap();
        multi_app.replace_subscriptions(
            serde_json::from_str::<Vec<Subscription>>(
                r#"[{"id":"aaaa-1111","name":"Payments Alpha","tenantId":"tenant-a","isDefault":true}]"#,
            )
            .unwrap()
            .into(),
        );
        multi_app.append_query("alpha payments");
        let frame = terminal
            .draw(|frame| render(frame, &mut multi_app))
            .unwrap();
        let row_cells = &frame.buffer.content()[320..400];
        let highlighted_chars: String = row_cells
            .iter()
            .filter(|cell| cell.modifier.contains(ratatui::style::Modifier::UNDERLINED))
            .map(|cell| cell.symbol())
            .collect();
        // Only "Payments" and "Alpha" in the subscription name — none from "aaaa-1111" or "Alpha Org"!
        assert_eq!(highlighted_chars, "PaymentsAlpha");

        // Non-ASCII case mapping (including multi-byte lowercasing like `İ` -> `i\u{307}`)
        // preserves UTF-8 char boundaries without panicking.
        let unicode_needles = super::highlight_name_needles("straße équipe");
        assert_eq!(
            super::match_byte_ranges("Équipe Straße Nord", &unicode_needles),
            vec![
                (0, "Équipe".len()),
                ("Équipe ".len(), "Équipe Straße".len())
            ]
        );
        let dotted_i_needles = super::highlight_name_needles("İSTANBUL");
        assert_eq!(
            super::match_byte_ranges("İSTANBUL Core", &dotted_i_needles),
            vec![(0, "İSTANBUL".len())]
        );

        // Tenant mode highlights matches on both the tenant label row and secondary tenant ID row.
        let mut tenant_app = App::new(true);
        tenant_app.load_state = LoadState::Idle;
        tenant_app.descriptions = serde_json::from_str(
            r#"[{"tenantId":"tenant-alpha","displayName":"Contoso Cloud","defaultDomain":"contoso.example"}]"#,
        )
        .unwrap();
        tenant_app.replace_subscriptions(
            serde_json::from_str::<Vec<Subscription>>(
                r#"[{"id":"s1","name":"One","tenantId":"tenant-alpha","isDefault":true}]"#,
            )
            .unwrap()
            .into(),
        );
        tenant_app.append_query("alpha");
        let frame = terminal
            .draw(|frame| render(frame, &mut tenant_app))
            .unwrap();
        let tenant_id_row = &frame.buffer.content()[400..480];
        let id_highlighted: String = tenant_id_row
            .iter()
            .filter(|cell| cell.modifier.contains(ratatui::style::Modifier::UNDERLINED))
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(id_highlighted, "alpha");
    }

    #[test]
    fn seeded_refresh_ignores_pending_metadata_and_keeps_the_selected_subscription() {
        let mut app = App::from_query(subscriptions(), None, "hr".to_owned(), false, None);
        app.next();
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Some(Action::Refresh)
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        app.receive_accounts(&receiver);
        assert!(app.is_loading());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            None
        );
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        app.receive_accounts(&receiver);
        assert!(!app.is_loading());
        assert_eq!(app.query, "hr");
        assert_eq!(app.selected().unwrap().id, "1");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Some(Action::Refresh)
        );
    }

    #[test]
    fn seeded_tenant_shortlist_renders_supplied_labels_without_outsiders() {
        let mut app = tenant_query_app("north", Some(vec![0, 1]));
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let rendered: String = frame
            .buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("North Production"));
        assert!(rendered.contains("North Development"));
        assert!(rendered.contains("development.example"));
        assert!(rendered.contains("tenant-z"));
        assert!(rendered.contains("tenant-a"));
        assert!(!rendered.contains("Alpha Outside"));
        assert!(!rendered.contains("tenant-other"));
    }

    #[test]
    fn refresh_startup_defers_enter_before_refresh_started_arrives() {
        let mut app = App::for_accounts(false, true);
        app.replace_subscriptions(subscriptions().into());

        assert!(app.is_loading());
        assert!(app.is_refreshing());
        assert!(app.is_refresh_listing());
        assert_eq!(
            press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        assert!(footer(&mut app).contains("Waiting for Azure refresh to switch to Finance"));

        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, None);
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        assert_eq!(app.receive_accounts(&receiver).action, Some(Action::Select));
        assert_eq!(app.selected().unwrap().id, "0");
    }

    #[test]
    fn multiline_load_error_renders_cleanly_on_single_title_row() {
        let mut app = loaded_app();
        app.load_error = Some(
            "az account list failed with exit code 1: WARNING: preview\n\n  ERROR: Please run\taz login  \r\n"
                .to_owned(),
        );

        let mut terminal = Terminal::new(TestBackend::new(140, 6)).unwrap();
        let frame = terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let title_row: String = frame.buffer.content()[420..560]
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(
            title_row.contains(
                "Azure CLI error · az account list failed with exit code 1: WARNING: preview — ERROR: Please run az login"
            ),
            "unexpected title row: {title_row:?}"
        );
        assert!(!title_row.chars().any(char::is_control));
    }

    #[test]
    fn keeps_the_visible_end_of_a_long_query() {
        assert_eq!(trailing_width("123456", 4), "3456");
        assert_eq!(trailing_width("a界b", 3), "界b");
    }
    #[test]
    fn receive_accounts_reports_change_only_when_loader_updates_state() {
        let mut app = App::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();

        // Empty channel while loading must NOT report `changed` (prevents 20 Hz full redraws).
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: false,
                action: None,
            }
        );
        assert_eq!(poll_timeout(&app), std::time::Duration::from_millis(5));

        // Cached snapshot arrives -> changed: true, and poll_timeout relaxes to 50 ms.
        sender
            .send(LoadedAccounts::Cached(subscriptions(), vec![]))
            .unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: true,
                action: None,
            }
        );
        assert_eq!(poll_timeout(&app), std::time::Duration::from_millis(50));

        // Subsequent empty poll while still loading -> changed: false.
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: false,
                action: None,
            }
        );

        // Live subscriptions arrive -> changed: true.
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: true,
                action: None,
            }
        );

        // Superseded messages during QueuedRefresh -> changed: false.
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: false,
                action: None,
            }
        );

        // RefreshStarted -> changed: true.
        sender.send(LoadedAccounts::RefreshStarted).unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: true,
                action: None,
            }
        );

        // Deferred switch completed by Subscriptions -> changed: true, action: Some(Action::Select).
        assert_eq!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE), None);
        sender
            .send(LoadedAccounts::Subscriptions(subscriptions().into()))
            .unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: true,
                action: Some(Action::Select),
            }
        );

        // Tenants arrive -> changed: true, transitions to Idle.
        sender.send(LoadedAccounts::Tenants(vec![])).unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: true,
                action: None,
            }
        );
        assert!(!app.is_loading());

        // Once Idle, receive_accounts returns changed: false even if messages are queued.
        sender
            .send(LoadedAccounts::Failed("ignored".to_owned()))
            .unwrap();
        assert_eq!(
            app.receive_accounts(&receiver),
            PollOutcome {
                changed: false,
                action: None,
            }
        );

        // Failed while loading -> changed: true.
        let mut failed_app = App::new(false);
        let (fail_tx, fail_rx) = std::sync::mpsc::channel();
        fail_tx
            .send(LoadedAccounts::Failed("boom".to_owned()))
            .unwrap();
        assert_eq!(
            failed_app.receive_accounts(&fail_rx),
            PollOutcome {
                changed: true,
                action: None,
            }
        );

        // Disconnected while loading -> changed: true.
        let mut disc_app = App::new(false);
        let (disc_tx, disc_rx) = std::sync::mpsc::channel();
        drop(disc_tx);
        assert_eq!(
            disc_app.receive_accounts(&disc_rx),
            PollOutcome {
                changed: true,
                action: None,
            }
        );
    }

    #[cfg(unix)]
    mod loader_concurrency {
        use super::super::{LoadedAccounts, load_accounts};
        use crate::{azure::AzureCli, cache::Cache};
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            path::PathBuf,
            sync::{
                MutexGuard,
                atomic::{AtomicU64, Ordering},
                mpsc,
            },
            thread,
            time::Duration,
        };

        pub(super) struct FakeLoaderEnv {
            pub(super) dir: PathBuf,
            pub(super) azure: AzureCli,
            _guard: MutexGuard<'static, ()>,
        }

        impl FakeLoaderEnv {
            pub(super) fn new(script: &str) -> Self {
                let guard = crate::azure::tests::SCRIPT_LOCK
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let dir = std::env::temp_dir().join(format!(
                    "azc-tui-loader-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir_all(&dir).unwrap();
                let script_path = dir.join("az");
                fs::write(&script_path, script).unwrap();
                fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
                Self {
                    dir,
                    azure: AzureCli::with_executable(script_path),
                    _guard: guard,
                }
            }

            pub(super) fn cache(&self) -> Cache {
                Cache::new(self.dir.join("azure"), self.azure.executable())
            }
        }

        impl Drop for FakeLoaderEnv {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.dir);
            }
        }

        #[test]
        fn non_refresh_load_overlaps_subscriptions_and_tenants_and_delivers_subscriptions_first() {
            let env = FakeLoaderEnv::new(
                r#"#!/bin/sh
directory=${0%/*}
case "$*" in
  'account list --output json --only-show-errors')
    attempts=0
    while [ ! -f "$directory/tenants-started" ]; do
      attempts=$((attempts + 1))
      if [ "$attempts" -ge 800 ]; then
        echo "list_tenants did not overlap with list_subscriptions" >&2
        exit 1
      fi
      sleep 0.01
    done
    printf '[{"id":"sub-1","name":"Alpha","tenantId":"tenant-a","isDefault":true}]\n'
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json')
    touch "$directory/tenants-started"
    attempts=0
    while [ ! -f "$directory/release-tenants" ]; do
      attempts=$((attempts + 1))
      if [ "$attempts" -ge 800 ]; then
        echo "timed out waiting for release-tenants" >&2
        exit 1
      fi
      sleep 0.01
    done
    printf '[{"tenantId":"tenant-a","displayName":"Tenant A","defaultDomain":"a.example"}]\n'
    ;;
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    touch "$directory/tenants-started"
    printf '[{"tenantId":"tenant-a","displayName":"Tenant A","defaultDomain":"a.example"}]\n'
    ;;
  *)
    exit 2
    ;;
esac
"#,
            );
            let azure = env.azure.clone();
            let cache = env.cache();
            let (sender, receiver) = mpsc::channel();
            let dir = env.dir.clone();
            let handle = thread::spawn(move || load_accounts(&azure, Some(&cache), false, &sender));

            let first = receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("Subscriptions must arrive while tenant metadata is still blocked");
            match first {
                LoadedAccounts::Subscriptions(subs) => {
                    assert_eq!(subs.len(), 1);
                    assert_eq!(subs[0].id, "sub-1");
                }
                other => panic!("expected LoadedAccounts::Subscriptions first, got {other:?}"),
            }

            fs::write(dir.join("release-tenants"), b"ok").unwrap();

            let second = receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("Tenants must arrive once released");
            match second {
                LoadedAccounts::Tenants(tenants) => {
                    assert_eq!(tenants.len(), 1);
                    assert_eq!(tenants[0].display_name, "Tenant A");
                }
                _ => panic!("expected LoadedAccounts::Tenants second"),
            }
            assert!(handle.join().unwrap());
        }

        #[test]
        fn refresh_load_finishes_subscriptions_before_starting_tenants() {
            let env = FakeLoaderEnv::new(
                r#"#!/bin/sh
directory=${0%/*}
case "$*" in
  'account list --output json --only-show-errors --refresh')
    sleep 0.05
    printf '[{"id":"sub-1","name":"Alpha","tenantId":"tenant-a","isDefault":true}]\n'
    touch "$directory/refresh-finished"
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json' | \
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    if [ ! -f "$directory/refresh-finished" ]; then
      touch "$directory/started-before-refresh"
      echo "tenant query started before refresh finished" >&2
      exit 1
    fi
    printf '[{"tenantId":"tenant-a","displayName":"Tenant A","defaultDomain":"a.example"}]\n'
    ;;
  *)
    exit 2
    ;;
esac
"#,
            );
            let cache = env.cache();
            let (sender, receiver) = mpsc::channel();
            assert!(load_accounts(&env.azure, Some(&cache), true, &sender));
            assert!(!env.dir.join("started-before-refresh").exists());

            let messages: Vec<_> = receiver.try_iter().collect();
            assert!(matches!(
                messages.first(),
                Some(LoadedAccounts::RefreshStarted)
            ));
            assert!(matches!(
                messages.get(1),
                Some(LoadedAccounts::Subscriptions(_))
            ));
            assert!(matches!(
                messages.get(2),
                Some(LoadedAccounts::Tenants(tenants)) if tenants.len() == 1 && tenants[0].display_name == "Tenant A"
            ));
        }
    }

    fn subscriptions_1000() -> Vec<Subscription> {
        (0..1_000)
            .map(|index| Subscription {
                id: format!("{index:08x}-0000-4000-8000-{index:012x}"),
                name: format!("Enterprise Cloud Subscription Workload {index:04} - Production"),
                tenant_id: format!("tenant-{:02}", index % 5),
                is_default: index == 0,
            })
            .collect()
    }

    fn median_nanos(mut samples: Vec<u128>) -> u128 {
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    #[test]
    #[ignore]
    fn bench_render_list_1000_subscriptions() {
        use std::hint::black_box;
        use std::time::Instant;

        let descriptions: Vec<TenantDescription> = (0..5)
            .map(|index| TenantDescription {
                tenant_id: format!("tenant-{index:02}"),
                display_name: format!("Enterprise Tenant {index:02}"),
                default_domain: format!("tenant{index:02}.example.com"),
            })
            .collect();

        // 1. Active render() throughput with 1,000 visible/filtered subscriptions
        let mut active_app = App::from_query(
            subscriptions_1000(),
            Some(descriptions.clone()),
            String::new(),
            false,
            None,
        );
        assert_eq!(active_app.filtered.len(), 1_000);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for _ in 0..20 {
            terminal
                .draw(|frame| render(frame, black_box(&mut active_app)))
                .unwrap();
        }
        let mut render_samples = Vec::with_capacity(100);
        for _ in 0..100 {
            let start = Instant::now();
            terminal
                .draw(|frame| render(frame, black_box(&mut active_app)))
                .unwrap();
            render_samples.push(start.elapsed().as_nanos());
        }
        let render_median_ns = median_nanos(render_samples.clone());
        let render_mean_ns = render_samples.iter().sum::<u128>() / render_samples.len() as u128;

        // 2. Loading render() throughput (e.g. cached 1,000 subscriptions while refreshing/updating)
        let mut loading_app = App::from_query(
            subscriptions_1000(),
            Some(descriptions),
            String::new(),
            false,
            None,
        );
        loading_app.load_state = LoadState::LoadingTenants { refreshing: false };
        for _ in 0..20 {
            terminal
                .draw(|frame| render(frame, black_box(&mut loading_app)))
                .unwrap();
        }
        let mut loading_render_samples = Vec::with_capacity(100);
        for _ in 0..100 {
            let start = Instant::now();
            terminal
                .draw(|frame| render(frame, black_box(&mut loading_app)))
                .unwrap();
            loading_render_samples.push(start.elapsed().as_nanos());
        }
        let loading_render_median_ns = median_nanos(loading_render_samples);

        // 3. Simulated 40 empty background-load polls (2 seconds at 50ms poll interval)
        let (_sender, receiver) = std::sync::mpsc::channel::<LoadedAccounts>();
        for _ in 0..10 {
            let outcome = loading_app.receive_accounts(black_box(&receiver));
            if outcome.changed {
                terminal
                    .draw(|frame| render(frame, black_box(&mut loading_app)))
                    .unwrap();
            }
        }
        let mut idle_poll_samples = Vec::with_capacity(50);
        for _ in 0..50 {
            let start = Instant::now();
            for _ in 0..40 {
                let outcome = loading_app.receive_accounts(black_box(&receiver));
                if outcome.changed {
                    terminal
                        .draw(|frame| render(frame, black_box(&mut loading_app)))
                        .unwrap();
                }
            }
            idle_poll_samples.push(start.elapsed().as_nanos());
        }
        let idle_poll_median_ns = median_nanos(idle_poll_samples.clone());
        let idle_poll_mean_ns =
            idle_poll_samples.iter().sum::<u128>() / idle_poll_samples.len() as u128;

        println!(
            "BENCH render_1000_idle: median={:.2}us mean={:.2}us | render_1000_loading: median={:.2}us | 40_empty_loading_polls: median={:.2}us mean={:.2}us",
            render_median_ns as f64 / 1_000.0,
            render_mean_ns as f64 / 1_000.0,
            loading_render_median_ns as f64 / 1_000.0,
            idle_poll_median_ns as f64 / 1_000.0,
            idle_poll_mean_ns as f64 / 1_000.0,
        );

        #[cfg(unix)]
        {
            use std::fs;

            let env = loader_concurrency::FakeLoaderEnv::new(
                r#"#!/bin/sh
sleep 0.15
case "$*" in
  'account list --output json --only-show-errors')
    printf '[{"id":"sub-1","name":"Alpha","tenantId":"tenant-a","isDefault":true}]\n'
    ;;
  'rest --method get --url /tenants?api-version=2022-12-01 --query value[].{tenantId:tenantId,displayName:displayName,defaultDomain:defaultDomain} --output json')
    printf '[{"tenantId":"tenant-a","displayName":"Tenant A","defaultDomain":"a.example"}]\n'
    ;;
  'account list --all --query [].{tenantId:tenantId,displayName:tenantDisplayName,defaultDomain:tenantDefaultDomain} --output json --only-show-errors')
    printf '[{"tenantId":"tenant-a","displayName":"Tenant A","defaultDomain":"a.example"}]\n'
    ;;
  *)
    exit 2
    ;;
esac
"#,
            );
            let azure = &env.azure;
            let cache = env.cache();
            // Warmup
            {
                let (tx, _rx) = std::sync::mpsc::channel();
                let _ = fs::remove_dir_all(env.dir.join("azure"));
                super::load_accounts(azure, Some(&cache), false, &tx);
            }
            let mut load_samples = Vec::with_capacity(5);
            for _ in 0..5 {
                let _ = fs::remove_dir_all(env.dir.join("azure"));
                let (tx, rx) = std::sync::mpsc::channel();
                let start = Instant::now();
                assert!(super::load_accounts(
                    black_box(azure),
                    Some(&cache),
                    false,
                    &tx
                ));
                let elapsed = start.elapsed().as_nanos();
                let msgs: Vec<_> = rx.try_iter().collect();
                assert_eq!(msgs.len(), 2);
                load_samples.push(elapsed);
            }
            let load_median_ms = median_nanos(load_samples.clone()) as f64 / 1_000_000.0;
            let load_mean_ms = (load_samples.iter().sum::<u128>() / load_samples.len() as u128)
                as f64
                / 1_000_000.0;
            println!(
                "BENCH load_accounts_150ms_az: median={load_median_ms:.2}ms mean={load_mean_ms:.2}ms"
            );
        }
    }
}
