//! Modos interactivos (`-i`) construidos con ratatui + crossterm.
//!
//! - [`run_search`]: filtrar en vivo, navegar, revelar en el explorador,
//!   renombrar y enviar a la papelera.
//! - [`run_duplicates`]: seleccionar duplicados y enviarlos a la papelera.
//!
//! En la búsqueda el teclado escribe la consulta, por eso las acciones usan
//! combinaciones con Ctrl: `Ctrl+R` renombrar, `Ctrl+D` papelera, `Ctrl+U` vaciar.
//! El terminal se restaura siempre, incluso ante un panic (guard con `Drop` +
//! hook de panic).

use std::collections::HashSet;
use std::io::{IsTerminal, Stdout, stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, TerminalOptions, Viewport};

use crate::duplicates::DupGroup;
use crate::output::{TextKind, format_size, name_spans};
use crate::protocol;
use crate::search::{Entry, Filters, Hit, Matcher};

type Term = Terminal<CrosstermBackend<Stdout>>;

type PanicHook = Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Restaura el hook de panic original incluso si falla la inicialización del terminal.
struct HookGuard {
    previous_hook: Option<PanicHook>,
}

impl HookGuard {
    fn install() -> Self {
        let previous: PanicHook = Arc::from(std::panic::take_hook());
        let previous_for_hook = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            ratatui::restore();
            previous_for_hook(info);
        }));
        Self {
            previous_hook: Some(previous),
        }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous_hook.take() {
            std::panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

/// Posee el terminal en modo raw + pantalla alternativa y lo restaura al salir.
struct Guard {
    terminal: Term,
    _hook: HookGuard,
}

impl Guard {
    fn new() -> Result<Self> {
        if !stdout().is_terminal() {
            bail!("el modo interactivo necesita un terminal (la salida no es una TTY)");
        }
        let hook = HookGuard::install();

        crossterm::terminal::enable_raw_mode()?;
        crossterm::execute!(stdout(), crossterm::terminal::EnterAlternateScreen)?;
        let terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Fullscreen,
            },
        )?;
        Ok(Self {
            terminal,
            _hook: hook,
        })
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

/// `true` solo para los eventos de pulsación (Windows también emite eventos de liberación).
fn is_press(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
}

fn move_selection(state: &mut ListState, delta: i64, len: usize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let current = state.selected().unwrap_or(0) as i64;
    let next = (current + delta).clamp(0, len as i64 - 1) as usize;
    state.select(Some(next));
}

/// Valida un nombre de archivo tecleado por el usuario antes de renombrar.
fn validate_new_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        bail!("nombre de archivo vacío o no válido");
    }
    if name.contains(['/', '\\', '\0']) {
        bail!("el nombre no puede contener separadores de ruta");
    }
    Ok(())
}

// =============================================================== Búsqueda ===

#[derive(Clone, Copy)]
struct SearchStyle {
    case_sensitive: bool,
    regex: bool,
}

enum Mode {
    Normal,
    Rename(String),
    ConfirmTrash,
}

struct SearchApp<'a> {
    root: &'a Path,
    entries: Vec<Entry>,
    filters: &'a Filters,
    style: SearchStyle,
    query: String,
    hits: Vec<Hit>,
    list: ListState,
    mode: Mode,
    /// Mensaje de aviso o error temporal (p. ej. una expresión regular inválida).
    error: Option<String>,
    /// Acciones realizadas (renombres, papelera), para resumirlas al salir.
    actions: Vec<String>,
    quit: bool,
}

impl<'a> SearchApp<'a> {
    /// Registra una acción realizada: se muestra en pantalla y se guarda para el resumen.
    fn notice(&mut self, message: String) {
        self.actions.push(message.clone());
        self.error = Some(message);
    }

    fn refresh(&mut self) {
        match Matcher::new(&self.query, self.style.case_sensitive, self.style.regex) {
            Ok(matcher) => {
                self.hits = crate::search::run(&self.entries, &matcher, self.filters);
                self.error = None;
            }
            Err(err) => self.error = Some(format!("{err:#}")),
        }
        if self.hits.is_empty() {
            self.list.select(None);
        } else if self.list.selected().is_none_or(|i| i >= self.hits.len()) {
            self.list.select(Some(0));
        }
    }

    fn selected_path(&self) -> Option<PathBuf> {
        self.list.selected().map(|i| self.hits[i].entry.path())
    }

    fn reveal_selected(&mut self) {
        if let Some(path) = self.selected_path() {
            self.error = match protocol::reveal_path(&path) {
                Ok(()) => None,
                Err(err) => Some(format!("No se pudo revelar {}: {err:#}", path.display())),
            };
        }
    }

    fn rename_selected(&mut self, new_name: String) {
        let Some(index) = self.list.selected() else {
            return;
        };
        let old = self.hits[index].entry.path();
        let result = validate_new_name(&new_name).and_then(|_| {
            let target = old.parent().unwrap_or(&old).join(&new_name);
            if target.exists() {
                bail!("ya existe {}", target.display());
            }
            std::fs::rename(&old, &target)
                .with_context(|| format!("no se pudo renombrar {}", old.display()))
        });
        match result {
            Ok(()) => {
                let old_rel = self.hits[index].entry.rel.clone();
                let new_rel = old_rel.with_file_name(&new_name);
                for entry in &mut self.entries {
                    if entry.rel == old_rel {
                        entry.rel = new_rel.clone();
                        entry.name.clone_from(&new_name);
                    }
                }
                self.refresh();
                if !self.hits.is_empty() {
                    self.list.select(Some(index.min(self.hits.len() - 1)));
                }
                self.notice(format!("Renombrado a {new_name}"));
            }
            Err(err) => self.error = Some(format!("{err:#}")),
        }
    }

    fn trash_selected(&mut self) {
        let Some(index) = self.list.selected() else {
            return;
        };
        let path = self.hits[index].entry.path();
        match trash::delete(&path) {
            Ok(()) => {
                self.entries.retain(|entry| entry.path() != path);
                self.refresh();
                if !self.hits.is_empty() {
                    self.list.select(Some(index.min(self.hits.len() - 1)));
                }
                self.notice(format!("Enviado a la papelera: {}", path.display()));
            }
            Err(err) => self.error = Some(format!("No se pudo enviar a la papelera: {err}")),
        }
    }

    fn handle_normal(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, ctrl) {
            (KeyCode::Char('c'), true) | (KeyCode::Esc, _) => self.quit = true,
            (KeyCode::Char('r'), true) => {
                if let Some(index) = self.list.selected() {
                    let name = self.hits[index].entry.name.clone();
                    self.mode = Mode::Rename(name);
                }
            }
            (KeyCode::Char('d'), true) | (KeyCode::Delete, _) => {
                if self.list.selected().is_some() {
                    self.mode = Mode::ConfirmTrash;
                }
            }
            (KeyCode::Char('u'), true) => {
                self.query.clear();
                self.refresh();
            }
            (KeyCode::Enter, _) => self.reveal_selected(),
            (KeyCode::Up, _) => move_selection(&mut self.list, -1, self.hits.len()),
            (KeyCode::Down, _) => move_selection(&mut self.list, 1, self.hits.len()),
            (KeyCode::PageUp, _) => move_selection(&mut self.list, -10, self.hits.len()),
            (KeyCode::PageDown, _) => move_selection(&mut self.list, 10, self.hits.len()),
            (KeyCode::Char(c), false) => {
                self.query.push(c);
                self.refresh();
            }
            (KeyCode::Backspace, false) => {
                self.query.pop();
                self.refresh();
            }
            _ => {}
        }
    }

    fn handle_rename(&mut self, key: KeyEvent) {
        let Mode::Rename(buffer) = &mut self.mode else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Enter => {
                let new_name = std::mem::take(buffer);
                self.mode = Mode::Normal;
                self.rename_selected(new_name);
            }
            KeyCode::Backspace => {
                buffer.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => buffer.push(c),
            _ => {}
        }
    }

    fn handle_confirm(&mut self, key: KeyEvent) {
        self.mode = Mode::Normal;
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) || key.code == KeyCode::Enter
        {
            self.trash_selected();
        }
    }
}

fn draw_search(frame: &mut Frame, app: &mut SearchApp) {
    let [input_area, list_area, status_area, detail_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    // Cuadro de entrada: la consulta, o el nombre nuevo durante un renombrado.
    let (title, text) = match &app.mode {
        Mode::Normal | Mode::ConfirmTrash => (
            "Buscar  ·  Enter revelar · Ctrl+R renombrar · Ctrl+D papelera · Ctrl+U vaciar · Esc salir",
            app.query.clone(),
        ),
        Mode::Rename(buffer) => (
            "Nuevo nombre  ·  Enter confirmar · Esc cancelar",
            buffer.clone(),
        ),
    };
    let input_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    frame.render_widget(
        Paragraph::new(text)
            .style(input_style)
            .block(Block::bordered().title(title)),
        input_area,
    );

    let items: Vec<ListItem> = app
        .hits
        .iter()
        .map(|hit| ListItem::new(Line::from(name_spans(&hit.entry, &hit.ranges))))
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(format!("{} resultados", app.hits.len())))
        .highlight_symbol("▶ ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, list_area, &mut app.list);

    // Línea de estado: confirmación, aviso o contador.
    let status = match (&app.mode, &app.error) {
        (Mode::ConfirmTrash, _) => Line::styled(
            format!(
                "¿Enviar a la papelera «{}»?  y = sí · cualquier otra tecla = no",
                app.selected_path()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_default()
            ),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        (_, Some(message)) => Line::styled(message.clone(), Style::default().fg(Color::Yellow)),
        (_, None) => Line::raw(format!("Raíz: {}", app.root.display())),
    };
    frame.render_widget(Paragraph::new(status), status_area);

    let detail = app
        .list
        .selected()
        .map(|i| {
            let entry = &app.hits[i].entry;
            format!(
                "{}  ·  {}  ·  {}",
                entry.path().display(),
                if entry.is_dir {
                    "<DIR>".to_string()
                } else {
                    format_size(entry.size)
                },
                crate::output::mtime_rfc3339(entry)
            )
        })
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(Line::styled(detail, TextKind::Dim.style())),
        detail_area,
    );
}

/// Abre la búsqueda interactiva. Devuelve los mensajes de las acciones realizadas
/// (renombrados y envíos a la papelera) para mostrarlos al volver a la consola.
pub fn run_search(
    root: &Path,
    entries: Vec<Entry>,
    filters: &Filters,
    case_sensitive: bool,
    regex: bool,
) -> Result<Vec<String>> {
    let mut guard = Guard::new()?;
    let mut app = SearchApp {
        root,
        entries,
        filters,
        style: SearchStyle {
            case_sensitive,
            regex,
        },
        query: String::new(),
        hits: Vec::new(),
        list: ListState::default(),
        mode: Mode::Normal,
        error: None,
        actions: Vec::new(),
        quit: false,
    };
    app.refresh();

    loop {
        guard.terminal.draw(|frame| draw_search(frame, &mut app))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if !is_press(&key) {
            continue;
        }
        match app.mode {
            Mode::Normal => app.handle_normal(key),
            Mode::Rename(_) => app.handle_rename(key),
            Mode::ConfirmTrash => app.handle_confirm(key),
        }
        if app.quit {
            break;
        }
    }
    drop(guard);
    Ok(app.actions)
}

// ============================================================ Duplicados ===

/// Una fila de la lista: la cabecera de un grupo o uno de sus archivos.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Header(usize),
    File(usize, usize),
}

struct DupApp {
    root: PathBuf,
    /// Copia local de los grupos: se va recortando al enviar archivos a la papelera.
    groups: Vec<DupGroup>,
    rows: Vec<Row>,
    list: ListState,
    /// Archivos marcados, como `(índice de grupo, índice de archivo)`.
    selected: HashSet<(usize, usize)>,
    confirm: bool,
    message: Option<String>,
    trashed: Vec<PathBuf>,
    quit: bool,
}

impl DupApp {
    fn new(root: &Path, groups: &[DupGroup]) -> Self {
        let mut app = Self {
            root: root.to_path_buf(),
            groups: groups.to_vec(),
            rows: Vec::new(),
            list: ListState::default(),
            selected: HashSet::new(),
            confirm: false,
            message: None,
            trashed: Vec::new(),
            quit: false,
        };
        app.rebuild_rows();
        app
    }

    fn rebuild_rows(&mut self) {
        self.rows = self
            .groups
            .iter()
            .enumerate()
            .flat_map(|(g, group)| {
                std::iter::once(Row::Header(g)).chain(
                    group
                        .files
                        .iter()
                        .enumerate()
                        .map(move |(f, _)| Row::File(g, f)),
                )
            })
            .collect();
        self.selected.retain(|(g, f)| {
            self.groups
                .get(*g)
                .is_some_and(|group| *f < group.files.len())
        });
        if self.rows.is_empty() {
            self.list.select(None);
        } else if self.list.selected().is_none_or(|i| i >= self.rows.len()) {
            self.list.select(Some(0));
        }
    }

    /// Espacio que liberarían los archivos marcados.
    fn selected_bytes(&self) -> u64 {
        self.selected
            .iter()
            .filter_map(|(g, f)| self.groups.get(*g).map(|group| (group, *f)))
            .map(|(group, f)| group.files.get(f).map_or(0, |file| file.size))
            .sum()
    }

    fn toggle_current(&mut self) {
        if let Some(Row::File(g, f)) = self.list.selected().map(|i| self.rows[i])
            && !self.selected.insert((g, f))
        {
            self.selected.remove(&(g, f));
        }
    }

    /// Marca (o desmarca) todos los archivos de un grupo salvo el primero, que se conserva.
    fn toggle_group(&mut self, group: Option<usize>) {
        let Some(group) = group else { return };
        let Some(count) = self.groups.get(group).map(|g| g.files.len()) else {
            return;
        };
        let rest: Vec<(usize, usize)> = (1..count).map(|f| (group, f)).collect();
        let all_marked = rest.iter().all(|key| self.selected.contains(key));
        if all_marked {
            for key in rest {
                self.selected.remove(&key);
            }
        } else {
            self.selected.extend(rest);
        }
    }

    /// Marca (o desmarca) los sobrantes de todos los grupos a la vez.
    fn toggle_all(&mut self) {
        let any_unmarked = self
            .groups
            .iter()
            .enumerate()
            .any(|(g, group)| (1..group.files.len()).any(|f| !self.selected.contains(&(g, f))));
        for (g, group) in self.groups.iter().enumerate() {
            for f in 1..group.files.len() {
                if any_unmarked {
                    self.selected.insert((g, f));
                } else {
                    self.selected.remove(&(g, f));
                }
            }
        }
    }

    /// Envía a la papelera del sistema operativo los archivos marcados. Nunca se
    /// borra un grupo entero: si todos sus archivos están marcados, se conserva el
    /// primero. No hay borrado permanente en ningún caso.
    fn trash_selected(&mut self) {
        self.confirm = false;
        let mut marked: Vec<PathBuf> = Vec::new();
        let mut skipped_groups = 0usize;
        for (g, group) in self.groups.iter().enumerate() {
            let whole_group = (0..group.files.len()).all(|f| self.selected.contains(&(g, f)));
            if whole_group && !group.files.is_empty() {
                skipped_groups += 1;
                continue;
            }
            for (f, file) in group.files.iter().enumerate() {
                if self.selected.contains(&(g, f)) {
                    marked.push(file.path.clone());
                }
            }
        }
        if marked.is_empty() {
            self.message = Some(if skipped_groups > 0 {
                format!(
                    "Se omitieron {skipped_groups} grupo(s) por estar seleccionados todos sus archivos"
                )
            } else {
                "No hay archivos seleccionados (use Espacio, g o a)".to_string()
            });
            return;
        }
        let count = marked.len();
        match trash::delete_all(&marked) {
            Ok(()) => {
                self.trashed.extend(marked);
                let trashed: HashSet<&PathBuf> = HashSet::from_iter(&self.trashed);
                for group in &mut self.groups {
                    group.files.retain(|file| !trashed.contains(&file.path));
                }
                self.groups.retain(|group| group.files.len() >= 2);
                self.selected.clear();
                self.rebuild_rows();
                self.message = Some(format!("{count} archivos enviados a la papelera"));
            }
            Err(err) => self.message = Some(format!("No se pudo enviar a la papelera: {err}")),
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.confirm {
            if matches!(
                key.code,
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter
            ) {
                self.trash_selected();
            } else {
                self.confirm = false;
            }
            return;
        }
        let current_group = match self.list.selected().map(|i| self.rows[i]) {
            Some(Row::Header(g)) | Some(Row::File(g, _)) => Some(g),
            None => None,
        };
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char(' ') => self.toggle_current(),
            KeyCode::Char('g') => self.toggle_group(current_group),
            KeyCode::Char('a') => self.toggle_all(),
            KeyCode::Char('t') if !self.selected.is_empty() => self.confirm = true,
            KeyCode::Up => move_selection(&mut self.list, -1, self.rows.len()),
            KeyCode::Down => move_selection(&mut self.list, 1, self.rows.len()),
            KeyCode::PageUp => move_selection(&mut self.list, -10, self.rows.len()),
            KeyCode::PageDown => move_selection(&mut self.list, 10, self.rows.len()),
            _ => {}
        }
    }
}

fn draw_duplicates(frame: &mut Frame, app: &mut DupApp) {
    let [list_area, status_area, help_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| match *row {
            Row::Header(g) => {
                let group = &app.groups[g];
                ListItem::new(Line::styled(group.header(g + 1), TextKind::Header.style()))
            }
            Row::File(g, f) => {
                let marked = app.selected.contains(&(g, f));
                let group = &app.groups[g];
                let shown = crate::search::relative_display(&app.root, &group.files[f].path);
                let size = if group.sizes_differ() {
                    format!("  ({})", format_size(group.files[f].size))
                } else {
                    String::new()
                };
                ListItem::new(Line::from(vec![
                    Span::raw(if marked { "[x] " } else { "[ ] " }),
                    Span::styled(
                        shown,
                        Style::default().fg(if marked { Color::Yellow } else { Color::Reset }),
                    ),
                    Span::styled(size, TextKind::Dim.style()),
                ]))
            }
        })
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(format!("Duplicados en {}", app.root.display())))
        .highlight_symbol("▶ ")
        .highlight_style(Style::default().bg(Color::DarkGray));
    frame.render_stateful_widget(list, list_area, &mut app.list);

    let marked = app.selected.len();
    let status = if app.confirm {
        Line::styled(
            format!(
                "¿Enviar {marked} archivos ({}) a la papelera del sistema?  y = sí · otra tecla = no",
                format_size(app.selected_bytes())
            ),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    } else if let Some(message) = &app.message {
        Line::styled(message.clone(), Style::default().fg(Color::Yellow))
    } else {
        Line::raw(format!(
            "{} grupos · {} archivos duplicados · {} recuperables",
            app.groups.len(),
            app.groups.iter().map(|g| g.files.len()).sum::<usize>(),
            format_size(app.groups.iter().map(DupGroup::recoverable).sum::<u64>())
        ))
    };
    frame.render_widget(Paragraph::new(status), status_area);

    frame.render_widget(Paragraph::new(Line::styled(
        format!(
            "Espacio seleccionar · g resto del grupo · a todo · t papelera ({marked} marcados, {}) · q salir",
            format_size(app.selected_bytes())
        ),
        TextKind::Dim.style(),
    )), help_area);
}

/// Abre el selector interactivo de duplicados. Devuelve las rutas enviadas a la
/// papelera (vacío si no se envió nada).
pub fn run_duplicates(root: &Path, groups: &[DupGroup]) -> Result<Vec<PathBuf>> {
    let mut guard = Guard::new()?;
    let mut app = DupApp::new(root, groups);

    loop {
        guard
            .terminal
            .draw(|frame| draw_duplicates(frame, &mut app))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if !is_press(&key) {
            continue;
        }
        app.handle_key(key);
        if app.quit || app.groups.is_empty() {
            break;
        }
    }
    drop(guard);
    Ok(app.trashed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombres_invalidos_se_rechazan() {
        assert!(validate_new_name("notas.txt").is_ok());
        assert!(validate_new_name("").is_err());
        assert!(validate_new_name("..").is_err());
        assert!(validate_new_name("a/b.txt").is_err());
        assert!(validate_new_name("a\\b.txt").is_err());
    }

    #[test]
    fn no_permite_enviar_un_grupo_completo_a_la_papelera() {
        use crate::duplicates::DupFile;
        let group = DupGroup {
            kind: crate::duplicates::DupKind::Exact,
            hash: "abc".to_string(),
            files: vec![
                DupFile {
                    path: PathBuf::from("a.txt"),
                    size: 10,
                },
                DupFile {
                    path: PathBuf::from("b.txt"),
                    size: 10,
                },
            ],
        };
        let mut app = DupApp::new(Path::new("."), &[group]);
        app.selected.insert((0, 0));
        app.selected.insert((0, 1));
        app.trash_selected();
        assert!(app.trashed.is_empty());
        assert!(
            app.message
                .as_deref()
                .is_some_and(|m| m.contains("omitieron"))
        );
    }
}
