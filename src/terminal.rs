use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

const SCROLLBACK_LINES: usize = 5000;

#[derive(Default)]
pub struct Replies(Vec<u8>);

impl vt100::Callbacks for Replies {
    fn unhandled_csi(&mut self, screen: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, params: &[&[u16]], c: char) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.0.extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
            }
            (None, 'n', 5) => self.0.extend(b"\x1b[0n"),
            (None, 'c', 0) => self.0.extend(b"\x1b[?62;22c"),
            (Some(b'>'), 'c', 0) => self.0.extend(b"\x1b[>0;0;0c"),
            _ => {}
        }
    }
}

pub struct Terminal {
    pub parser: Arc<Mutex<vt100::Parser<Replies>>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    size: (u16, u16),
    /// Ancla y extremo arrastrado, (fila, columna) de la vista, ambos inclusive.
    // shortcut: no sigue al texto si llega salida o se recorre el historial; se borra al teclear.
    pub selection: Option<((u16, u16), (u16, u16))>,
}

impl Terminal {
    pub fn spawn(cwd: &Path, rows: u16, cols: u16, notify: Sender<()>) -> io::Result<Self> {
        let (rows, cols) = (rows.max(1), cols.max(1));
        let pair = native_pty_system()
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(io::Error::other)?;

        let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut cmd = CommandBuilder::new(shell);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(pair.master.take_writer().map_err(io::Error::other)?));
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK_LINES, Replies::default())));

        let (thread_parser, thread_writer) = (parser.clone(), writer.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let replies = {
                    let Ok(mut p) = thread_parser.lock() else { break };
                    p.process(&buf[..n]);
                    std::mem::take(&mut p.callbacks_mut().0)
                };
                if !replies.is_empty() && let Ok(mut w) = thread_writer.lock()
                {
                    let _ = w.write_all(&replies).and_then(|_| w.flush());
                }
                if notify.send(()).is_err() { break; }
            }
            let _ = notify.send(());
        });

        Ok(Self { parser, writer, master: pair.master, child, size: (rows, cols), selection: None })
    }

    pub fn write(&self, bytes: &[u8]) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(bytes).and_then(|_| w.flush());
        }
    }

    pub fn paste(&self, text: &str) {
        let bracketed = self.parser.lock().is_ok_and(|p| p.screen().bracketed_paste());
        if bracketed {
            self.write(format!("\x1b[200~{}\x1b[201~", text).as_bytes());
        } else {
            self.write(text.as_bytes());
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(1), cols.max(1));
        if self.size == (rows, cols) { return; }
        self.size = (rows, cols);
        // Columnas fuera del nuevo ancho harían restar por debajo de cero en `contents_between`.
        self.selection = None;
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        if let Ok(mut p) = self.parser.lock() {
            p.screen_mut().set_size(rows, cols);
        }
    }

    pub fn scroll(&self, delta: isize) {
        if let Ok(mut p) = self.parser.lock() {
            let cur = p.screen().scrollback() as isize;
            p.screen_mut().set_scrollback((cur + delta).max(0) as usize);
        }
    }

    /// Rueda del ratón en (`col`, `row`) de la terminal.
    pub fn wheel(&self, up: bool, col: u16, row: u16) {
        let Ok(p) = self.parser.lock() else { return };
        let bytes = wheel_bytes(p.screen(), up, col, row);
        drop(p);
        match bytes {
            Some(b) => self.write(&b),
            None => self.scroll(if up { 3 } else { -3 }),
        }
    }

    /// Selección ordenada; un clic sin arrastre no selecciona nada.
    pub fn selection_range(&self) -> Option<((u16, u16), (u16, u16))> {
        let (a, b) = self.selection?;
        (a != b).then(|| if a <= b { (a, b) } else { (b, a) })
    }

    pub fn selected_text(&self) -> Option<String> {
        let ((sr, sc), (er, ec)) = self.selection_range()?;
        let p = self.parser.lock().ok()?;
        Some(p.screen().contents_between(sr, sc, er, ec + 1))
    }

    pub fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub fn send_key(&self, key: KeyEvent) {
        let app_cursor = self.parser.lock().is_ok_and(|p| p.screen().application_cursor());
        if let Some(bytes) = key_to_bytes(key, app_cursor) {
            if let Ok(mut p) = self.parser.lock() {
                p.screen_mut().set_scrollback(0);
            }
            self.write(&bytes);
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn key_to_bytes(key: KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let m = key.modifiers;
    let ctrl = m.contains(KeyModifiers::CONTROL);
    let alt = m.contains(KeyModifiers::ALT);
    let modp = 1 + m.contains(KeyModifiers::SHIFT) as u8 + 2 * alt as u8 + 4 * ctrl as u8;

    let csi_final = |c: char| -> Vec<u8> {
        if modp > 1 { format!("\x1b[1;{}{}", modp, c).into_bytes() }
        else if app_cursor && "ABCD".contains(c) { format!("\x1bO{}", c).into_bytes() }
        else { format!("\x1b[{}", c).into_bytes() }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if modp > 1 { format!("\x1b[{};{}~", n, modp).into_bytes() } else { format!("\x1b[{}~", n).into_bytes() }
    };

    let bytes = match key.code {
        KeyCode::Char(c) if ctrl => {
            let b = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                ' ' | '@' | '2' => 0,
                '[' | '3' => 27,
                '\\' | '4' => 28,
                ']' | '5' => 29,
                '^' | '6' => 30,
                '_' | '-' | '7' => 31,
                _ => return None,
            };
            if alt { vec![27, b] } else { vec![b] }
        }
        KeyCode::Char(c) => {
            let mut v = if alt { vec![27] } else { Vec::new() };
            v.extend(c.to_string().into_bytes());
            v
        }
        KeyCode::Enter => if alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() },
        KeyCode::Backspace => if alt { vec![27, 0x7f] } else if ctrl { vec![0x08] } else { vec![0x7f] },
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![27],
        KeyCode::Up => csi_final('A'),
        KeyCode::Down => csi_final('B'),
        KeyCode::Right => csi_final('C'),
        KeyCode::Left => csi_final('D'),
        KeyCode::Home => csi_final('H'),
        KeyCode::End => csi_final('F'),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) => {
            let c = (b'P' + n - 1) as char;
            if modp > 1 { format!("\x1b[1;{}{}", modp, c).into_bytes() } else { format!("\x1bO{}", c).into_bytes() }
        }
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][(n - 5) as usize]),
        _ => return None,
    };

    Some(bytes)
}

/// Lo que la rueda manda al programa si la pidió (vim, htop...); en pantalla alternativa
/// sin ratón (less, man) se traduce a flechas como hace xterm. `None` = recorrer el historial.
fn wheel_bytes(screen: &vt100::Screen, up: bool, col: u16, row: u16) -> Option<Vec<u8>> {
    use vt100::{MouseProtocolEncoding, MouseProtocolMode};
    let button: u32 = if up { 64 } else { 65 };
    let (x, y) = (col as u32 + 1, row as u32 + 1);
    Some(match (screen.mouse_protocol_mode(), screen.mouse_protocol_encoding()) {
        (MouseProtocolMode::None, _) if screen.alternate_screen() => {
            let key = KeyEvent::new(if up { KeyCode::Up } else { KeyCode::Down }, KeyModifiers::empty());
            key_to_bytes(key, screen.application_cursor())?.repeat(3)
        }
        (MouseProtocolMode::None, _) => return None,
        (_, MouseProtocolEncoding::Sgr) => format!("\x1b[<{};{};{}M", button, x, y).into_bytes(),
        // X10 cabe en un byte por coordenada; UTF-8 codifica el mismo valor como carácter.
        (_, MouseProtocolEncoding::Utf8) => {
            let s: String = [button, x, y].iter().filter_map(|&n| char::from_u32(n + 32)).collect();
            format!("\x1b[M{}", s).into_bytes()
        }
        (_, MouseProtocolEncoding::Default) => {
            let mut bytes = b"\x1b[M".to_vec();
            bytes.extend([button, x, y].map(|n| (n + 32).min(255) as u8));
            bytes
        }
    })
}

/// Dibuja la vista y devuelve dónde va el cursor; `sel` pinta la selección.
pub fn render(term: &Terminal, buf: &mut ratatui::buffer::Buffer, area: ratatui::layout::Rect, sel: ratatui::style::Style) -> Option<(u16, u16)> {
    use ratatui::style::{Color, Modifier, Style};
    let conv = |c: vt100::Color| match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    };

    let parser = term.parser.lock().ok()?;
    let screen = parser.screen();
    let range = term.selection_range();
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(cell) = screen.cell(row, col) else { continue };
            if cell.is_wide_continuation() { continue; }
            let (mut fg, mut bg) = (conv(cell.fgcolor()), conv(cell.bgcolor()));
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
                // Invertir el color por defecto no tiene efecto; se fuerza contraste.
                if fg == Color::Reset { fg = Color::Black; }
                if bg == Color::Reset { bg = Color::White; }
            }
            let mut style = Style::default().fg(fg).bg(bg);
            if cell.bold() { style = style.add_modifier(Modifier::BOLD); }
            if cell.dim() { style = style.add_modifier(Modifier::DIM); }
            if cell.italic() { style = style.add_modifier(Modifier::ITALIC); }
            if cell.underline() { style = style.add_modifier(Modifier::UNDERLINED); }
            if range.is_some_and(|(s, e)| (row, col) >= s && (row, col) <= e) { style = style.patch(sel); }
            let symbol = if cell.has_contents() { cell.contents() } else { " " };
            buf[(area.x + col, area.y + row)].set_symbol(symbol).set_style(style);
        }
    }

    // En el historial el cursor no corresponde a la vista.
    if screen.hide_cursor() || screen.scrollback() > 0 { return None; }
    let (row, col) = screen.cursor_position();
    (row < area.height && col < area.width).then_some((area.x + col, area.y + row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn k(code: KeyCode, m: KeyModifiers) -> Vec<u8> { key_to_bytes(KeyEvent::new(code, m), false).unwrap() }

    #[test]
    fn keys_encode_as_xterm() {
        assert_eq!(k(KeyCode::Char('c'), KeyModifiers::CONTROL), vec![3]);
        assert_eq!(k(KeyCode::Char('b'), KeyModifiers::ALT), b"\x1bb");
        assert_eq!(k(KeyCode::Left, KeyModifiers::CONTROL), b"\x1b[1;5D");
        assert_eq!(k(KeyCode::Up, KeyModifiers::empty()), b"\x1b[A");
        assert_eq!(key_to_bytes(KeyEvent::new(KeyCode::Up, KeyModifiers::empty()), true).unwrap(), b"\x1bOA");
        assert_eq!(k(KeyCode::Delete, KeyModifiers::empty()), b"\x1b[3~");
        assert_eq!(k(KeyCode::F(5), KeyModifiers::empty()), b"\x1b[15~");
        assert_eq!(k(KeyCode::Char('ñ'), KeyModifiers::empty()), "ñ".as_bytes());
    }

    #[test]
    fn answers_cursor_position_query() {
        let mut p = vt100::Parser::new_with_callbacks(5, 10, 0, Replies::default());
        p.process(b"ab\x1b[6n");
        assert_eq!(p.callbacks().0, b"\x1b[1;3R");
    }

    #[test]
    fn wheel_goes_to_history_arrows_or_mouse_protocol() {
        let mut p = vt100::Parser::new(5, 10, 100);
        assert_eq!(wheel_bytes(p.screen(), true, 0, 0), None);
        p.process(b"\x1b[?1049h\x1b[?1h");
        assert_eq!(wheel_bytes(p.screen(), false, 0, 0).unwrap(), b"\x1bOB\x1bOB\x1bOB");
        p.process(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(wheel_bytes(p.screen(), true, 2, 3).unwrap(), b"\x1b[<64;3;4M");
        p.process(b"\x1b[?1006l");
        assert_eq!(wheel_bytes(p.screen(), false, 2, 3).unwrap(), b"\x1b[M\x61\x23\x24");
    }

    #[test]
    fn selection_copies_visible_text() {
        let (tx, _rx) = mpsc::channel();
        let mut t = Terminal::spawn(Path::new("/"), 3, 10, tx).unwrap();
        // Parser propio: la salida de la shell va al original y no interfiere.
        t.parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(3, 10, 0, Replies::default())));
        t.parser.lock().unwrap().process(b"hola mundo\r\nadios");
        t.selection = Some(((1, 2), (0, 5)));
        assert_eq!(t.selected_text().unwrap(), "mundo\nadi");
        t.selection = Some(((0, 1), (0, 1)));
        assert_eq!(t.selected_text(), None, "un clic no selecciona");
        t.selection = Some(((0, 0), (0, 3)));
        t.resize(3, 2);
        assert_eq!(t.selection, None, "redimensionar invalida las columnas");
    }

    #[test]
    fn wheel_scrolls_shell_history() {
        let (tx, rx) = mpsc::channel();
        let t = Terminal::spawn(Path::new("/"), 5, 40, tx).unwrap();
        t.write(b"for i in $(seq 1 50); do echo L$i; done\r");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !t.parser.lock().unwrap().screen().contents().contains("L50") && Instant::now() < deadline {
            let _ = rx.recv_timeout(Duration::from_millis(200));
        }
        t.wheel(true, 0, 0);
        let p = t.parser.lock().unwrap();
        assert_eq!(p.screen().scrollback(), 3);
        assert!(!p.screen().contents().contains("L50"), "{}", p.screen().contents());
    }

    #[test]
    fn runs_shell_and_exits() {
        let (tx, rx) = mpsc::channel();
        let mut t = Terminal::spawn(Path::new("/"), 10, 40, tx).unwrap();
        t.write(b"echo wyv$((40+2)); exit\r");
        // El canal se cierra cuando el lector ve EOF: toda la salida ya está procesada.
        let deadline = Instant::now() + Duration::from_secs(10);
        while rx.recv_timeout(Duration::from_secs(10)).is_ok() && Instant::now() < deadline {}
        assert!(t.has_exited());
        assert!(t.parser.lock().unwrap().screen().contents().contains("wyv42"));
    }
}