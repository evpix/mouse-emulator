//! Оверлей: изображение mouse-emulator-scroll.png в точке привязки прокрутки.
//! Override-redirect окно (мимо WM), пустая INPUT-форма делает окно
//! «прозрачным» для кликов. Если PNG не найден, режим прокрутки работает,
//! а при Win+4 на месте якоря рисуется текстовое предупреждение.
//!
//! Здесь же — плашка «режим прокрутки недоступен» (guard.rs запрещает
//! включение): коротко всплывает у курсора и гаснет по таймеру.

use std::error::Error;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
	ChangeGCAux, Char2b, ClipOrdering, Colormap, ColormapAlloc, ConfigureWindowAux,
	ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Font, Gcontext, ImageFormat,
	ImageOrder, Rectangle, Screen, StackMode, VisualClass, Visualtype, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::guard::Deny;

/// Радиус зоны прокрутки (без учёта PNG). Используется scroll.rs
/// для мёртвой зоны: дальше радиуса начинается прокрутка.
pub const RADIUS: i16 = 28;
/// Пиксели с альфой ниже порога вырезаются из видимой формы окна:
/// без композитора они были бы непрозрачными. 1 — сохранять всё сглаживание.
const ALPHA_CUTOFF: u8 = 8;

/// put_image влезает в один запрос до ~256 КБ — большие картинки
/// рисуем горизонтальными полосами.
const MAX_REQUEST_DATA: usize = 262_140;

/// Предупреждение «mouse-emulator-scroll.png не найден»: размер плашки и текст.
const WARN_W: u16 = 440;
const WARN_H: u16 = 48;
const WARN_TEXT: &str = "mouse-emulator-scroll.png not found: ~/.local/share/icons/ or near the binary";
/// Шрифт «fixed» — встроен в X.Org, есть всегда.
const WARN_FONT: &[u8] = b"fixed";
/// Метрики «fixed» (6x13): ширина символа и подъём над базовой линией.
const GLYPH_W: i16 = 6;
const ASCENT: i16 = 11;
const DESCENT: i16 = 2;

/// Сколько висит плашка «режим прокрутки недоступен».
const NOTIFY_MS: u64 = 1800;
/// Её размеры: высота и отступ текста от краёв.
const NOTIFY_H: u16 = 48;
const NOTIFY_PAD: i16 = 24;
/// Шрифт плашки: вариант с кодировкой ISO10646 рисует кириллицу;
/// обычный «fixed» (Latin-1) — только латиницу, тогда тексты английские.
const NOTIFY_FONT_UNI: &[u8] = b"-*-fixed-medium-r-*-*-*-*-*-*-*-*-*-iso10646-1";
const NOTIFY_FONT: &[u8] = b"fixed";
/// Тексты плашки — по одному на причину [Deny].
const NOTIFY_RU: [&str; Deny::COUNT] = [
	"Режим прокрутки недоступен: это не окно программы",
	"Режим прокрутки недоступен: здесь нечего прокручивать",
];
const NOTIFY_EN: [&str; Deny::COUNT] = [
	"Scroll mode unavailable: not an application window",
	"Scroll mode unavailable: no scrolling in this window",
];

pub struct Overlay {
	conn: Arc<RustConnection>,
	root: Window,
	/// Ширина экрана: не дать плашке уведомления выйти за экран.
	screen_width: u16,
	window: Window,
	gc: Gcontext,
	/// Свой colormap ARGB-визуала, если создавали (иначе None).
	colormap: Option<Colormap>,
	visible: bool,
	/// None — mouse-emulator-scroll.png не найден: прокрутка работает как обычно,
	/// а при Win+4 показывается предупреждение.
	image: Option<ScrollImage>,
	/// Ресурсы предупреждения (шрифт, GC, раскладка текста), если PNG нет.
	warn: Option<Warn>,
	/// Плашка «режим прокрутки недоступен» (None — нет шрифта).
	notify: Option<Notify>,
	/// Какая причина сейчас показана (индекс в notify.plates).
	notify_shown: usize,
	/// До какого момента плашка висит (None — скрыта).
	notify_until: Option<Instant>,
	width: i16,
	height: i16,
}

/// Картинка, уже упакованная под put_image (ZPixmap, depth 24/32,
/// байтовый порядок сервера), плюс видимая форма по альфе.
struct ScrollImage {
	width: u16,
	height: u16,
	depth: u8,
	data: Vec<u8>,
	mask: Vec<Rectangle>,
}

/// Текстовое предупреждение «mouse-emulator-scroll.png не найден».
struct Warn {
	window: Window,
	gc: Gcontext,
	font: Font,
	text: Vec<Char2b>,
	x: i16,
	y: i16,
	bg: u32,
	fg: u32,
	border: u32,
}

/// Плашка «режим прокрутки недоступен»: фон, рамка и текст (шрифт fixed);
/// показывается у курсора на NOTIFY_MS. Тексты — по числу причин [Deny].
struct Notify {
	window: Window,
	gc: Gcontext,
	font: Font,
	/// Готовые тексты: UTF-16 под image_text16 + отступ слева.
	plates: Vec<(Vec<Char2b>, i16)>,
	y: i16,
	width: i16,
	height: i16,
	bg: u32,
	fg: u32,
	border: u32,
}

impl Notify {
	fn draw(&self, reason: usize, conn: &RustConnection) {
		let Some((text, x)) = &self.plates.get(reason) else {
			return;
		};
		let full = Rectangle {
			x: 0,
			y: 0,
			width: self.width as u16,
			height: self.height as u16,
		};
		let inner = Rectangle {
			x: 1,
			y: 1,
			width: self.width as u16 - 2,
			height: self.height as u16 - 2,
		};
		let _ = conn.change_gc(self.gc, &ChangeGCAux::new().foreground(self.bg));
		let _ = conn.poly_fill_rectangle(self.window, self.gc, &[full]);
		let _ = conn.change_gc(self.gc, &ChangeGCAux::new().foreground(self.border));
		let _ = conn.poly_rectangle(self.window, self.gc, &[inner]);
		let _ = conn.change_gc(self.gc, &ChangeGCAux::new().foreground(self.fg));
		let _ = conn.image_text16(self.window, self.gc, *x, self.y, text);
		let _ = conn.flush();
	}
}

impl Warn {
	/// Плашка + рамка + текст (рисуется на главном окне оверлея).
	fn draw(&self, conn: &RustConnection) {
		let full = Rectangle {
			x: 0,
			y: 0,
			width: WARN_W,
			height: WARN_H,
		};
		let inner = Rectangle {
			x: 1,
			y: 1,
			width: WARN_W - 2,
			height: WARN_H - 2,
		};
		let _ = conn.change_gc(self.gc, &ChangeGCAux::new().foreground(self.bg));
		let _ = conn.poly_fill_rectangle(self.window, self.gc, &[full]);
		let _ = conn.change_gc(self.gc, &ChangeGCAux::new().foreground(self.border));
		let _ = conn.poly_rectangle(self.window, self.gc, &[inner]);
		let _ = conn.change_gc(self.gc, &ChangeGCAux::new().foreground(self.fg));
		let _ = conn.image_text16(self.window, self.gc, self.x, self.y, &self.text);
		let _ = conn.flush();
	}
}

impl Overlay {
	pub fn new(conn: Arc<RustConnection>, root: Window) -> Result<Self, Box<dyn Error>> {
		let screen = conn
			.setup()
			.roots
			.iter()
			.find(|s| s.root == root)
			.ok_or("экран для root-окна не найден")?
			.clone();

		// Прозрачность даёт ARGB32-визуал (нужен композитный менеджер).
		// Нет такого визуала — рисуем PNG без прозрачности на визуале root.
		let (depth, visual) = match find_argb_visual(&screen) {
			Some(v) => (32u8, v),
			None => (
				screen.root_depth,
				find_visual(&screen, screen.root_visual).ok_or("визуал root-окна не найден")?,
			),
		};
		let fmt = PixelFormat::new(&conn, depth, &visual);

		let image = find_scroll_png().and_then(|path| load_scroll_image(&fmt, &path).ok());
		if image.is_none() {
			eprintln!("Оверлей: mouse-emulator-scroll.png не найден — при Win+4 будет показано предупреждение.");
		}
		let (width, height) = match &image {
			Some(img) => (img.width as i16, img.height as i16),
			None => (WARN_W as i16, WARN_H as i16),
		};

		// Для визуала, отличного от root, нужен свой colormap.
		let colormap = if fmt.argb {
			let cmap = conn.generate_id()?;
			conn.create_colormap(ColormapAlloc::NONE, cmap, root, visual.visual_id)?;
			Some(cmap)
		} else {
			None
		};

		let window = conn.generate_id()?;
		let aux = CreateWindowAux::new()
			.override_redirect(1)
			// 0 = полностью прозрачный ARGB-пиксель (без альфы — белый).
			.background_pixel(if fmt.argb { 0 } else { screen.white_pixel })
			.border_pixel(0) // обязателен, когда depth окна ≠ depth родителя
			.colormap(colormap.unwrap_or(screen.default_colormap))
			.event_mask(EventMask::EXPOSURE);
		conn.create_window(
			depth,
			window,
			root,
			0,
			0,
			width as u16,
			height as u16,
			0,
			WindowClass::INPUT_OUTPUT,
			visual.visual_id,
			&aux,
		)?;

		// Входная форма — пустая (клики проходят сквозь).
		shape::rectangles(
			&*conn,
			SO::SET,
			SK::INPUT,
			ClipOrdering::UNSORTED,
			window,
			0,
			0,
			&[],
		)?;

		// PNG нет — готовим плашку предупреждения (шрифт + GC).
		let warn = if image.is_none() {
			build_warning(&conn, window, &fmt).ok()
		} else {
			None
		};

		// Видимая форма: по альфе картинки; без PNG — вся плашка
		// (или ничего, если даже шрифт «fixed» недоступен).
		match (&image, &warn) {
			(Some(img), _) => set_bounding_shape(&conn, window, &img.mask)?,
			(None, Some(_)) => set_bounding_shape(
				&conn,
				window,
				&[Rectangle {
					x: 0,
					y: 0,
					width: WARN_W,
					height: WARN_H,
				}],
			)?,
			(None, None) => set_bounding_shape(&conn, window, &[])?,
		}

		let gc = conn.generate_id()?;
		conn.create_gc(gc, window, &CreateGCAux::new().line_width(2))?;

		// Плашка «режим прокрутки недоступен» (guard.rs). Нет шрифта —
		// предупреждение просто не показывается, режим всё равно не включится.
		let notify =
			build_notify(&conn, root, visual.visual_id, depth, colormap.unwrap_or(screen.default_colormap), &fmt).ok();
		if notify.is_none() {
			eprintln!("Оверлей: шрифт fixed недоступен — уведомление о запрете прокрутки не показывается.");
		}

		Ok(Self {
			conn,
			root,
			screen_width: screen.width_in_pixels,
			window,
			gc,
			colormap,
			visible: false,
			image,
			warn,
			notify,
			notify_shown: 0,
			notify_until: None,
			width,
			height,
		})
	}

	/// Показать картинку (или предупреждение) с центром в точке курсора.
	pub fn show(&mut self, x: i16, y: i16) {
		let aux = ConfigureWindowAux::new()
			.x((x - self.width / 2) as i32)
			.y((y - self.height / 2) as i32)
			.stack_mode(StackMode::ABOVE);
		let _ = self.conn.configure_window(self.window, &aux);
		let _ = self.conn.map_window(self.window);
		self.visible = true;
		self.redraw();
	}

	pub fn hide(&mut self) {
		if self.visible {
			let _ = self.conn.unmap_window(self.window);
			let _ = self.conn.flush();
			self.visible = false;
		}
	}

	/// Показать у курсора плашку «режим прокрутки недоступен» на NOTIFY_MS.
	pub fn notify(&mut self, deny: Deny) {
		let Some(notify) = &self.notify else {
			return;
		};
		let reply = self
			.conn
			.query_pointer(self.root)
			.ok()
			.and_then(|cookie| cookie.reply().ok());
		// Плашка — над курсором (не перекрывать то, куда он смотрит),
		// у верхнего края экрана — под ним; за боковые не выходим.
		let (x, y) = match reply {
			Some(p) => (i32::from(p.root_x), i32::from(p.root_y)),
			None => (i32::from(self.screen_width) / 2, 0),
		};
		let nx = (x - notify.width as i32 / 2)
			.clamp(0, i32::from(self.screen_width.saturating_sub(notify.width as u16)));
		let ny = if y - notify.height as i32 - 12 >= 0 {
			y - notify.height as i32 - 12
		} else {
			y + 20
		};
		let aux = ConfigureWindowAux::new().x(nx).y(ny).stack_mode(StackMode::ABOVE);
		let _ = self.conn.configure_window(notify.window, &aux);
		let _ = self.conn.map_window(notify.window);
		self.notify_shown = deny as usize;
		notify.draw(self.notify_shown, &self.conn);
		self.notify_until = Some(Instant::now() + Duration::from_millis(NOTIFY_MS));
	}

	/// Висит ли сейчас плашка уведомления (для таймера главного цикла).
	pub fn notify_visible(&self) -> bool {
		self.notify_until.is_some()
	}

	/// Погасить плашку, когда NOTIFY_MS вышло (вызывается по тику цикла).
	pub fn notify_tick(&mut self) {
		if let Some(until) = self.notify_until {
			if Instant::now() >= until {
				self.notify_until = None;
				if let Some(notify) = &self.notify {
					let _ = self.conn.unmap_window(notify.window);
					let _ = self.conn.flush();
				}
			}
		}
	}

	pub fn redraw(&self) {
		// Плашка уведомления может висеть и без якоря прокрутки.
		if let (Some(notify), Some(_)) = (&self.notify, self.notify_until) {
			notify.draw(self.notify_shown, &self.conn);
		}
		if !self.visible {
			return;
		}
		let Some(img) = &self.image else {
			// PNG нет: рисуем текстовое предупреждение.
			if let Some(w) = &self.warn {
				w.draw(&self.conn);
			}
			return;
		};
		// Большие картинки режем на полосы: один запрос ≤ 256 КБ.
		let stride = img.width as usize * 4;
		let rows = (MAX_REQUEST_DATA / stride.max(1)).max(1);
		let mut y = 0usize;
		while y < img.height as usize {
			let n = rows.min(img.height as usize - y);
			let data = &img.data[y * stride..(y + n) * stride];
			let _ = self.conn.put_image(
				ImageFormat::Z_PIXMAP,
				self.window,
				self.gc,
				img.width,
				n as u16,
				0,
				y as i16,
				0,
				img.depth,
				data,
			);
			y += n;
		}
		let _ = self.conn.flush();
	}

	pub fn destroy(&self) {
		let _ = self.conn.destroy_window(self.window);
		if let Some(w) = &self.warn {
			let _ = self.conn.free_gc(w.gc);
			let _ = self.conn.close_font(w.font);
		}
		if let Some(n) = &self.notify {
			let _ = self.conn.destroy_window(n.window);
			let _ = self.conn.free_gc(n.gc);
			let _ = self.conn.close_font(n.font);
		}
		if let Some(cmap) = self.colormap {
			let _ = self.conn.free_colormap(cmap);
		}
		let _ = self.conn.flush();
	}
}

/// Ищем mouse-emulator-scroll.png рядом с исполняемым файлом, затем в ~/.local/share/icons/.
fn find_scroll_png() -> Option<PathBuf> {
	let mut paths: Vec<PathBuf> = Vec::new();
	if let Ok(exe) = std::env::current_exe() {
		if let Some(dir) = exe.parent() {
			paths.push(dir.join("mouse-emulator-scroll.png"));
		}
	}
	if let Ok(home) = std::env::var("HOME") {
		paths.push(PathBuf::from(&home).join(".local/share/icons/mouse-emulator-scroll.png"));
	}
	for path in paths {
		if path.is_file() {
			return Some(path);
		}
	}
	None
}

/// Шрифт «fixed» + GC с раскладкой текста для плашки предупреждения.
fn build_warning(
	conn: &RustConnection,
	window: Window,
	fmt: &PixelFormat,
) -> Result<Warn, Box<dyn Error>> {
	let font = conn.generate_id()?;
	conn.open_font(font, WARN_FONT)?.check()?;
	let text: Vec<Char2b> = WARN_TEXT
		.encode_utf16()
		.map(|u| Char2b {
			byte1: (u >> 8) as u8,
			byte2: u as u8,
		})
		.collect();
	// Центрируем текст по метрикам «fixed» (6x13).
	let x = (WARN_W as i16 - GLYPH_W * text.len() as i16) / 2;
	let y = (WARN_H as i16 - ASCENT - DESCENT) / 2 + ASCENT;
	let gc = conn.generate_id()?;
	conn.create_gc(
		gc,
		window,
		&CreateGCAux::new()
			.font(font)
			.foreground(fmt.pixel(255, 255, 255, 255))
			.background(fmt.pixel(0, 0, 0, 255))
			.line_width(2),
	)?
	.check()?;
	Ok(Warn {
		window,
		gc,
		font,
		text,
		x,
		y,
		bg: fmt.pixel(0, 0, 0, 255),
		fg: fmt.pixel(255, 255, 255, 255),
		border: fmt.pixel(255, 0, 0, 255),
	})
}

/// Окно плашки «режим прокрутки недоступен»: шрифт (iso10646-вариант
/// «fixed» рисует кириллицу, обычный — латиницу), пустая INPUT-форма
/// (клики проходят сквозь) и GC с готовыми текстами для всех причин [Deny].
fn build_notify(
	conn: &RustConnection,
	root: Window,
	visual_id: u32,
	depth: u8,
	colormap: Colormap,
	fmt: &PixelFormat,
) -> Result<Notify, Box<dyn Error>> {
	let font_uni = conn.generate_id()?;
	let unicode = conn.open_font(font_uni, NOTIFY_FONT_UNI)?.check().is_ok();
	let (font, texts) = if unicode {
		(font_uni, &NOTIFY_RU)
	} else {
		let font = conn.generate_id()?;
		conn.open_font(font, NOTIFY_FONT)?.check()?;
		(font, &NOTIFY_EN)
	};
	// Тексты → UTF-16 для image_text16; ширина плашки — по самому длинному.
	let mut width = NOTIFY_PAD;
	let plates = texts
		.iter()
		.map(|text| {
			let chars: Vec<Char2b> = text
				.encode_utf16()
				.map(|u| Char2b {
					byte1: (u >> 8) as u8,
					byte2: u as u8,
				})
				.collect();
			width = width.max(NOTIFY_PAD + GLYPH_W * chars.len() as i16);
			(chars, NOTIFY_PAD / 2)
		})
		.collect();
	let height = NOTIFY_H;
	let window = conn.generate_id()?;
	let aux = CreateWindowAux::new()
		.override_redirect(1)
		.background_pixel(if fmt.argb { 0 } else { fmt.pixel(0, 0, 0, 255) })
		.border_pixel(0) // обязателен, когда depth окна ≠ depth родителя
		.colormap(colormap)
		.event_mask(EventMask::EXPOSURE);
	conn.create_window(
		depth,
		window,
		root,
		0,
		0,
		width as u16,
		height,
		0,
		WindowClass::INPUT_OUTPUT,
		visual_id,
		&aux,
	)?;
	// Пустая INPUT-форма: клики проходят сквозь плашку.
	shape::rectangles(
		conn,
		SO::SET,
		SK::INPUT,
		ClipOrdering::UNSORTED,
		window,
		0,
		0,
		&[],
	)?;
	let gc = conn.generate_id()?;
	conn.create_gc(
		gc,
		window,
		&CreateGCAux::new()
			.font(font)
			.foreground(fmt.pixel(255, 255, 255, 255))
			.background(fmt.pixel(0, 0, 0, 255))
			.line_width(2),
	)?
	.check()?;
	let y = (NOTIFY_H as i16 - ASCENT - DESCENT) / 2 + ASCENT;
	Ok(Notify {
		window,
		gc,
		font,
		plates,
		y,
		width,
		height: height as i16,
		bg: fmt.pixel(0, 0, 0, 255),
		fg: fmt.pixel(255, 255, 255, 255),
		border: fmt.pixel(255, 0, 0, 255),
	})
}

/// Как упаковать пиксель под put_image/GC конкретного визуала.
#[derive(Clone, Copy)]
struct PixelFormat {
	depth: u8,
	/// Есть альфа-канал (ARGB32) — рисуем с настоящей прозрачностью.
	argb: bool,
	lsb: bool,
	r_shift: u32,
	g_shift: u32,
	b_shift: u32,
	a_shift: u32,
}

impl PixelFormat {
	fn new(conn: &RustConnection, depth: u8, visual: &Visualtype) -> Self {
		Self {
			depth,
			argb: depth == 32,
			lsb: conn.setup().image_byte_order == ImageOrder::LSB_FIRST,
			r_shift: visual.red_mask.trailing_zeros(),
			g_shift: visual.green_mask.trailing_zeros(),
			b_shift: visual.blue_mask.trailing_zeros(),
			a_shift: 24, // ARGB32: альфа в старшем байте
		}
	}

	/// Значение пикселя (для GC и для упаковки в ZPixmap).
	fn pixel(&self, r: u8, g: u8, b: u8, a: u8) -> u32 {
		let (r, g, b, a) = if self.argb {
			// Render и композиторы ждут premultiplied alpha.
			let pm = |c: u8| (u16::from(c) * u16::from(a) + 127) / 255;
			(
				u32::from(pm(r)),
				u32::from(pm(g)),
				u32::from(pm(b)),
				u32::from(a),
			)
		} else {
			// Альфы нет: смешиваем с белым.
			let blend =
				|c: u8| (u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a)) + 127) / 255;
			(
				u32::from(blend(r)),
				u32::from(blend(g)),
				u32::from(blend(b)),
				0,
			)
		};
		(r << self.r_shift) | (g << self.g_shift) | (b << self.b_shift) | (a << self.a_shift)
	}

	/// Те же 4 байта в байтовом порядке сервера (pad для depth 24 = 0).
	fn bytes(&self, r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
		let px = self.pixel(r, g, b, a);
		if self.lsb {
			px.to_le_bytes()
		} else {
			px.to_be_bytes()
		}
	}
}

/// Стандартный ARGB32-визуал: depth 32, TrueColor, маски 0x00RRGGBB.
fn find_argb_visual(screen: &Screen) -> Option<Visualtype> {
	screen
		.allowed_depths
		.iter()
		.find(|d| d.depth == 32)?
		.visuals
		.iter()
		.find(|v| {
			v.class == VisualClass::TRUE_COLOR
				&& v.red_mask == 0x00ff_0000
				&& v.green_mask == 0x0000_ff00
				&& v.blue_mask == 0x0000_00ff
		})
		.cloned()
}

fn find_visual(screen: &Screen, id: u32) -> Option<Visualtype> {
	screen
		.allowed_depths
		.iter()
		.flat_map(|d| d.visuals.iter())
		.find(|v| v.visual_id == id)
		.cloned()
}

/// Видимая форма: горизонтальные полосы пикселей с альфой ≥ порога.
fn alpha_mask(rgba: &[u8], w: u32, h: u32) -> Vec<Rectangle> {
	let (w, h) = (w as usize, h as usize);
	let mut rects = Vec::new();
	let mut push = |x: usize, y: usize, len: usize| {
		rects.push(Rectangle {
			x: x as i16,
			y: y as i16,
			width: len as u16,
			height: 1,
		});
	};
	for y in 0..h {
		let row = &rgba[y * w * 4..(y + 1) * w * 4];
		let mut start: Option<usize> = None;
		for x in 0..w {
			if row[x * 4 + 3] >= ALPHA_CUTOFF {
				if start.is_none() {
					start = Some(x);
				}
			} else if let Some(s) = start.take() {
				push(s, y, x - s);
			}
		}
		if let Some(s) = start {
			push(s, y, w - s);
		}
	}
	rects
}

/// Ставим bounding-форму, разбивая на запросы (много тонких полос).
fn set_bounding_shape(
	conn: &RustConnection,
	window: Window,
	rects: &[Rectangle],
) -> Result<(), Box<dyn Error>> {
	const MAX_RECTS: usize = 8000;
	if rects.is_empty() {
		shape::rectangles(
			conn,
			SO::SET,
			SK::BOUNDING,
			ClipOrdering::UNSORTED,
			window,
			0,
			0,
			&[],
		)?;
		return Ok(());
	}
	for (i, chunk) in rects.chunks(MAX_RECTS).enumerate() {
		let op = if i == 0 { SO::SET } else { SO::UNION };
		shape::rectangles(
			conn,
			op,
			SK::BOUNDING,
			ClipOrdering::UNSORTED,
			window,
			0,
			0,
			chunk,
		)?;
	}
	Ok(())
}

/// Читает PNG и пакует его под put_image выбранного визуала.
fn load_scroll_image(fmt: &PixelFormat, path: &Path) -> Result<ScrollImage, Box<dyn Error>> {
	if fmt.depth != 24 && fmt.depth != 32 {
		return Err(format!(
			"нестандартная глубина экрана {} — оверлей не поддерживается",
			fmt.depth
		)
		.into());
	}
	let (w, h, rgba) = decode_png_rgba(path)?;
	let mut data = Vec::with_capacity(rgba.len());
	for px in rgba.chunks_exact(4) {
		data.extend_from_slice(&fmt.bytes(px[0], px[1], px[2], px[3]));
	}
	Ok(ScrollImage {
		width: w as u16,
		height: h as u16,
		depth: fmt.depth,
		mask: alpha_mask(&rgba, w, h),
		data,
	})
}

/// PNG → RGBA-буфер (палитра разворачивается, 16 бит срезается до 8;
/// как в icon.rs).
fn decode_png_rgba(path: &Path) -> Result<(u32, u32, Vec<u8>), Box<dyn Error>> {
	let mut decoder = png::Decoder::new(File::open(path)?);
	// EXPAND: палитра → RGB, младшие биты → 8 бит; STRIP_16: 16 бит → 8.
	decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
	let mut reader = decoder.read_info()?;
	let mut buf = vec![0; reader.output_buffer_size()];
	let info = reader.next_frame(&mut buf)?;
	let raw = &buf[..info.buffer_size()];

	let rgba: Vec<u8> = match info.color_type {
		png::ColorType::Rgba => raw.to_vec(),
		png::ColorType::Rgb => raw
			.chunks_exact(3)
			.flat_map(|p| [p[0], p[1], p[2], 255])
			.collect(),
		png::ColorType::Grayscale => raw.iter().flat_map(|&g| [g, g, g, 255]).collect(),
		png::ColorType::GrayscaleAlpha => raw
			.chunks_exact(2)
			.flat_map(|p| [p[0], p[0], p[0], p[1]])
			.collect(),
		png::ColorType::Indexed => return Err("палитра не развёрнута".into()),
	};
	Ok((info.width, info.height, rgba))
}
