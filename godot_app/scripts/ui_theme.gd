extends RefCounted
class_name UiStyle

## 移动端统一视觉样式工具（深暗磨砂面板 + 玫瑰金高亮 + 全热区 >= 44pt）。

const COLOR_PANEL_BG := Color(0.08, 0.06, 0.10, 0.88)
const COLOR_MODAL_BG := Color(0.07, 0.05, 0.09, 0.94)
const COLOR_BORDER := Color(0.86, 0.45, 0.58, 0.72)
const COLOR_BTN_NORMAL := Color(0.16, 0.12, 0.20, 0.90)
const COLOR_BTN_HOVER := Color(0.28, 0.18, 0.30, 0.95)
const COLOR_BTN_PRESSED := Color(0.75, 0.30, 0.46, 0.98)
const COLOR_BTN_DISABLED := Color(0.12, 0.11, 0.14, 0.55)
const COLOR_TEXT := Color(0.97, 0.95, 0.97, 1.0)
const COLOR_ACCENT := Color(1.0, 0.62, 0.74, 1.0)


static func make_panel_style(bg: Color = COLOR_PANEL_BG, radius: int = 12, border_width: int = 2) -> StyleBoxFlat:
	var sb := StyleBoxFlat.new()
	sb.bg_color = bg
	sb.border_color = COLOR_BORDER
	sb.set_border_width_all(border_width)
	sb.set_corner_radius_all(radius)
	sb.content_margin_left = 14.0
	sb.content_margin_right = 14.0
	sb.content_margin_top = 10.0
	sb.content_margin_bottom = 10.0
	return sb


static func style_button(btn: Button, font_size: int = 22, min_size: Vector2 = Vector2(88, 46)) -> void:
	btn.custom_minimum_size = min_size
	btn.focus_mode = Control.FOCUS_NONE
	btn.add_theme_font_size_override("font_size", font_size)
	btn.add_theme_color_override("font_color", COLOR_TEXT)
	btn.add_theme_color_override("font_hover_color", Color.WHITE)
	btn.add_theme_color_override("font_pressed_color", Color.WHITE)
	btn.add_theme_color_override("font_disabled_color", Color(0.55, 0.52, 0.58, 0.85))
	btn.add_theme_stylebox_override("normal", _btn_box(COLOR_BTN_NORMAL, COLOR_BORDER, 1))
	btn.add_theme_stylebox_override("hover", _btn_box(COLOR_BTN_HOVER, COLOR_ACCENT, 2))
	btn.add_theme_stylebox_override("pressed", _btn_box(COLOR_BTN_PRESSED, COLOR_ACCENT, 2))
	btn.add_theme_stylebox_override("disabled", _btn_box(COLOR_BTN_DISABLED, Color(0.35, 0.30, 0.38, 0.5), 1))


static func style_active_toggle(btn: Button, active: bool) -> void:
	if active:
		btn.add_theme_stylebox_override("normal", _btn_box(COLOR_BTN_PRESSED, COLOR_ACCENT, 2))
	else:
		btn.add_theme_stylebox_override("normal", _btn_box(COLOR_BTN_NORMAL, COLOR_BORDER, 1))


static func _btn_box(bg: Color, border: Color, bw: int) -> StyleBoxFlat:
	var sb := StyleBoxFlat.new()
	sb.bg_color = bg
	sb.border_color = border
	sb.set_border_width_all(bw)
	sb.set_corner_radius_all(8)
	sb.content_margin_left = 12.0
	sb.content_margin_right = 12.0
	sb.content_margin_top = 6.0
	sb.content_margin_bottom = 6.0
	return sb
