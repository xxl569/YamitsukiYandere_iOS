extends Control
class_name TitleOverlay

## 标题菜单覆盖层（背景透明透出 StageViewport 的 TitleBG.am2，纯无状态信号发射）。

signal start_new_pressed
signal continue_pressed
signal open_load_pressed
signal open_gallery_pressed
signal open_recollection_pressed
signal open_bgm_pressed
signal open_settings_pressed

var _btn_start: Button
var _btn_continue: Button
var _btn_load: Button
var _btn_gallery: Button
var _btn_recollection: Button
var _btn_bgm: Button
var _btn_settings: Button
var _all_buttons: Array[Button] = []


func _ready() -> void:
	set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	mouse_filter = Control.MOUSE_FILTER_STOP

	# 顶部左侧精致标题徽标（不遮挡主体动态插画中心）
	var title_box := PanelContainer.new()
	title_box.position = Vector2(36, 32)
	title_box.add_theme_stylebox_override("panel", UiStyle.make_panel_style(Color(0.08, 0.04, 0.10, 0.72), 14, 2))
	add_child(title_box)

	var title_vbox := VBoxContainer.new()
	title_vbox.add_theme_constant_override("separation", 4)
	title_box.add_child(title_vbox)

	var main_lbl := Label.new()
	main_lbl.text = "病みつきヤンデレハーレム！"
	main_lbl.add_theme_font_size_override("font_size", 32)
	main_lbl.add_theme_color_override("font_color", Color(1.0, 0.88, 0.93, 1.0))
	main_lbl.add_theme_color_override("font_outline_color", Color(0.18, 0.02, 0.08, 1.0))
	main_lbl.add_theme_constant_override("outline_size", 4)
	title_vbox.add_child(main_lbl)

	var sub_lbl := Label.new()
	sub_lbl.text = "简体中文原生移植版 · VAL-0063"
	sub_lbl.add_theme_font_size_override("font_size", 18)
	sub_lbl.add_theme_color_override("font_color", UiStyle.COLOR_ACCENT)
	title_vbox.add_child(sub_lbl)

	# 右侧响应式主菜单卡片（每按钮高 >= 52px，满足 >=44pt 移动端触控热区）
	var menu_panel := PanelContainer.new()
	menu_panel.anchor_left = 1.0
	menu_panel.anchor_right = 1.0
	menu_panel.anchor_top = 0.5
	menu_panel.anchor_bottom = 0.5
	menu_panel.offset_left = -316.0
	menu_panel.offset_right = -36.0
	menu_panel.offset_top = -230.0
	menu_panel.offset_bottom = 230.0
	menu_panel.add_theme_stylebox_override("panel", UiStyle.make_panel_style(UiStyle.COLOR_PANEL_BG, 16, 2))
	add_child(menu_panel)

	var vbox := VBoxContainer.new()
	vbox.add_theme_constant_override("separation", 10)
	vbox.alignment = BoxContainer.ALIGNMENT_CENTER
	menu_panel.add_child(vbox)

	_btn_start = _add_menu_btn(vbox, "开始新游戏", func() -> void: start_new_pressed.emit())
	_btn_continue = _add_menu_btn(vbox, "继续游戏", func() -> void: continue_pressed.emit())
	_btn_load = _add_menu_btn(vbox, "读取存档", func() -> void: open_load_pressed.emit())
	_btn_gallery = _add_menu_btn(vbox, "CG 画廊", func() -> void: open_gallery_pressed.emit())
	_btn_recollection = _add_menu_btn(vbox, "回想鉴赏", func() -> void: open_recollection_pressed.emit())
	_btn_bgm = _add_menu_btn(vbox, "BGM 鉴赏", func() -> void: open_bgm_pressed.emit())
	_btn_settings = _add_menu_btn(vbox, "系统设置", func() -> void: open_settings_pressed.emit())


func _add_menu_btn(parent: Control, label: String, cb: Callable) -> Button:
	var btn := Button.new()
	btn.text = label
	UiStyle.style_button(btn, 24, Vector2(248, 52))
	btn.pressed.connect(cb)
	parent.add_child(btn)
	_all_buttons.push_back(btn)
	return btn


func set_continue_enabled(has_save: bool) -> void:
	if _btn_continue != null:
		_btn_continue.disabled = not has_save


func get_menu_button(key: String) -> Button:
	match key:
		"start": return _btn_start
		"continue": return _btn_continue
		"load": return _btn_load
		"gallery": return _btn_gallery
		"recollection": return _btn_recollection
		"bgm": return _btn_bgm
		"settings": return _btn_settings
	return null


func reset_button_focus() -> void:
	for b in _all_buttons:
		b.release_focus()
