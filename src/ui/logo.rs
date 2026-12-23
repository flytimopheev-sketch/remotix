//! Векторный фирменный знак Remotix для шапки окна.
//!
//! Рисуется через Cairo, а не загружается из SVG-файла: так знак одинаково
//! чётко выглядит при любом масштабе и в установленной программе, и при
//! запуске из исходников, не завися от наличия librsvg в системе.

use gtk4::cairo::{self, LineCap, LineJoin};
use gtk4::prelude::*;

/// Создаёт квадратный значок логотипа заданного размера в пикселях.
pub fn header_logo(size: i32) -> gtk4::DrawingArea {
    let area = gtk4::DrawingArea::new();
    area.set_content_width(size);
    area.set_content_height(size);
    area.set_halign(gtk4::Align::Center);
    area.set_valign(gtk4::Align::Center);
    area.set_can_target(false);
    area.set_draw_func(move |_, cr, width, height| {
        draw_logo(cr, f64::from(width), f64::from(height));
    });
    area
}

/// Рисует знак в системе координат исходного SVG 128×128.
fn draw_logo(cr: &cairo::Context, width: f64, height: f64) {
    let side = width.min(height).max(1.0);
    let scale = side / 128.0;
    let _ = cr.save();
    cr.translate((width - side) / 2.0, (height - side) / 2.0);
    cr.scale(scale, scale);

    // Тёмная скруглённая плитка с мягким градиентом.
    rounded_rect(cr, 4.0, 4.0, 120.0, 120.0, 30.0);
    let bg = cairo::LinearGradient::new(10.0, 8.0, 118.0, 124.0);
    bg.add_color_stop_rgb(0.0, 0.122, 0.173, 0.267);
    bg.add_color_stop_rgb(0.55, 0.071, 0.106, 0.173);
    bg.add_color_stop_rgb(1.0, 0.035, 0.055, 0.090);
    let _ = cr.set_source(&bg);
    let _ = cr.fill();

    // Тёплое свечение в верхнем левом углу плитки.
    let _ = cr.save();
    rounded_rect(cr, 4.0, 4.0, 120.0, 120.0, 30.0);
    cr.clip();
    let glow = cairo::RadialGradient::new(34.0, 22.0, 4.0, 34.0, 22.0, 86.0);
    glow.add_color_stop_rgba(0.0, 1.0, 0.62, 0.32, 0.20);
    glow.add_color_stop_rgba(1.0, 1.0, 0.62, 0.32, 0.0);
    let _ = cr.set_source(&glow);
    let _ = cr.paint();
    let _ = cr.restore();

    // Тонкая светлая кромка.
    rounded_rect(cr, 5.5, 5.5, 117.0, 117.0, 28.5);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
    cr.set_line_width(3.0);
    let _ = cr.stroke();

    // Оранжевая монограмма «R»: вертикаль, чаша и уходящая вправо нога.
    let mark = cairo::LinearGradient::new(38.0, 28.0, 92.0, 100.0);
    mark.add_color_stop_rgb(0.0, 1.0, 0.706, 0.369);
    mark.add_color_stop_rgb(1.0, 0.949, 0.361, 0.239);
    let _ = cr.set_source(&mark);
    cr.set_line_width(13.0);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.move_to(40.0, 96.0);
    cr.line_to(40.0, 32.0);
    cr.line_to(61.0, 32.0);
    cr.curve_to(77.0, 32.0, 86.0, 40.5, 86.0, 54.0);
    cr.curve_to(86.0, 67.0, 77.0, 75.0, 63.0, 76.0);
    cr.line_to(88.0, 96.0);
    let _ = cr.stroke();

    // Бирюзовая точка связи в правом верхнем углу — «удалённое соединение».
    let accent = cairo::LinearGradient::new(96.0, 24.0, 102.0, 42.0);
    accent.add_color_stop_rgb(0.0, 0.447, 0.910, 0.980);
    accent.add_color_stop_rgb(1.0, 0.196, 0.722, 0.847);
    cr.arc(99.0, 33.0, 7.5, 0.0, std::f64::consts::TAU);
    let _ = cr.set_source(&accent);
    let _ = cr.fill();
    cr.arc(99.0, 33.0, 14.5, 0.0, std::f64::consts::TAU);
    cr.set_source_rgba(0.447, 0.910, 0.980, 0.35);
    cr.set_line_width(3.0);
    let _ = cr.stroke();

    let _ = cr.restore();
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + width - radius, y + radius, radius, -pi / 2.0, 0.0);
    cr.arc(
        x + width - radius,
        y + height - radius,
        radius,
        0.0,
        pi / 2.0,
    );
    cr.arc(x + radius, y + height - radius, radius, pi / 2.0, pi);
    cr.arc(x + radius, y + radius, radius, pi, 3.0 * pi / 2.0);
    cr.close_path();
}
