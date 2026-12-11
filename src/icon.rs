//! Загрузка PNG-иконки для трея (конвертация в ARGB32 для StatusNotifierItem).

use std::error::Error;
use std::fs::File;
use std::path::{Path, PathBuf};

/// Ищем icon.png рядом с исполняемым файлом, затем в альтернативном
/// хранилище иконок ~/.local/share/icons/
/// (тот же каталог, что и для scroll.png оверлея).
pub fn load() -> Option<ksni::Icon> {
	let mut paths: Vec<PathBuf> = Vec::new();
	if let Ok(exe) = std::env::current_exe() {
		if let Some(dir) = exe.parent() {
			paths.push(dir.join("mouse-emulator-icon.png"));
		}
	}
	if let Ok(home) = std::env::var("HOME") {
		let home = PathBuf::from(home);
		paths.push(home.join(".local/share/icons/mouse-emulator-icon.png"));
	}
	for path in paths {
		match load_file(&path) {
			Ok(icon) => return Some(icon),
			Err(e) => eprintln!("Иконка {}: {e}", path.display()),
		}
	}
	None
}

fn load_file(path: &Path) -> Result<ksni::Icon, Box<dyn Error>> {
	let mut decoder = png::Decoder::new(File::open(path)?);
	// EXPAND: палитра → RGB, младшие биты → 8 бит; STRIP_16: 16 бит → 8.
	decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
	let mut reader = decoder.read_info()?;
	let mut buf = vec![0; reader.output_buffer_size()];
	let info = reader.next_frame(&mut buf)?;
	let raw = &buf[..info.buffer_size()];

	let mut rgba: Vec<u8> = match info.color_type {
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
	for px in rgba.chunks_exact_mut(4) {
		px.rotate_right(1); // RGBA → ARGB (порядок, требуемый ksni)
	}
	Ok(ksni::Icon {
		width: info.width as i32,
		height: info.height as i32,
		data: rgba,
	})
}
