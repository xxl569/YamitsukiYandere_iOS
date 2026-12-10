extends Control
class_name DialogueHud

## 对话底栏与移动端触控工具条（零 GDScript 打字机计时器，严格按 UiSnapshot.visible_chars 渲染）。

signal quick_save_pressed
signal quick_load_pressed
signal save_pressed
signal load_pressed
signal backlog_pressed
signal rollback_pressed
signal auto_pressed
signal skip_pressed
signal hide_ui_pressed
signal settings_pressed
signal title_pressed

var _bottom_panel: PanelContainer
var _speaker_panel: PanelContainer
var _speaker_label: Label
var _status_label: Label
var _body_rtl: RichTextLabel
var _indicator_label: Label
var _tool_buttons: Dictionary = {} # String -> Button


func _ready() -> void:
	set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	mouse_filter = Control.MOUSE_FILTER_IGNORE

	# 底部对白主容器（宽居中、高 232px，移动端清晰易读）
	var bottom_wrap := VBoxContainer.new()
	bottom_wrap.anchor_left = 0.0
	bottom_wrap.anchor_right = 1.0
	bottom_wrap.anchor_top = 1.0
	bottom_wrap.anchor_bottom = 1.0
	bottom_wrap.offset_left = 24.0
	bottom_wrap.offset_right = -24.0
	bottom_wrap.offset_top = -284.0
	bottom_wrap.offset_bottom = -10.0
	bottom_wrap.add_theme_constant_override("separation", 6)
	bottom_wrap.mouse_filter = Control.MOUSE_FILTER_IGNORE
	add_child(bottom_wrap)

	# 说话人铭牌 + 模式状态徽标行
	var header_row := HBoxContainer.new()
	header_row.mouse_filter = Control.MOUSE_FILTER_IGNORE
	header_row.add_theme_constant_override("separation", 12)
	bottom_wrap.add_child(header_row)

	_speaker_panel = PanelContainer.new()
	_speaker_panel.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_speaker_panel.add_theme_stylebox_override("panel", UiStyle.make_panel_style(Color(0.20, 0.09, 0.16, 0.92), 10, 2))
	header_row.add_child(_speaker_panel)

	_speaker_label = Label.new()
	_speaker_label.text = ""
	_speaker_label.add_theme_font_size_override("font_size", 26)
	_speaker_label.add_theme_color_override("font_color", UiStyle.COLOR_ACCENT)
	_speaker_label.add_theme_color_override("font_outline_color", Color.BLACK)
	_speaker_label.add_theme_constant_override("outline_size", 3)
	_speaker_panel.add_child(_speaker_label)

	var spacer := Control.new()
	spacer.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	spacer.mouse_filter = Control.MOUSE_FILTER_IGNORE
	header_row.add_child(spacer)

	_status_label = Label.new()
	_status_label.text = ""
	_status_label.add_theme_font_size_override("font_size", 20)
	_status_label.add_theme_color_override("font_color", Color(1.0, 0.85, 0.55, 1.0))
	_status_label.add_theme_color_override("font_outline_color", Color.BLACK)
	_status_label.add_theme_constant_override("outline_size", 2)
	header_row.add_child(_status_label)

	# 对白底栏卡片（文本区 + 触控工具条）
	_bottom_panel = PanelContainer.new()
	_bottom_panel.size_flags_vertical = Control.SIZE_EXPAND_FILL
	_bottom_panel.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_bottom_panel.add_theme_stylebox_override("panel", UiStyle.make_panel_style(UiStyle.COLOR_PANEL_BG, 14, 2))
	bottom_wrap.add_child(_bottom_panel)

	var inner_vbox := VBoxContainer.new()
	inner_vbox.add_theme_constant_override("separation", 8)
	inner_vbox.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_bottom_panel.add_child(inner_vbox)

	# 正文区 + 翻页指示符
	var text_row := HBoxContainer.new()
	text_row.size_flags_vertical = Control.SIZE_EXPAND_FILL
	text_row.mouse_filter = Control.MOUSE_FILTER_IGNORE
	inner_vbox.add_child(text_row)

	_body_rtl = RichTextLabel.new()
	_body_rtl.bbcode_enabled = false
	_body_rtl.scroll_active = false
	_body_rtl.fit_content = false
	_body_rtl.clip_contents = true
	_body_rtl.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	_body_rtl.size_flags_vertical = Control.SIZE_EXPAND_FILL
	_body_rtl.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_body_rtl.add_theme_font_size_override("normal_font_size", 26)
	_body_rtl.add_theme_constant_override("line_separation", 8)
	_body_rtl.add_theme_color_override("default_color", UiStyle.COLOR_TEXT)
	_body_rtl.add_theme_color_override("font_outline_color", Color(0.05, 0.02, 0.06, 0.95))
	_body_rtl.add_theme_constant_override("outline_size", 3)
	_body_rtl.add_theme_color_override("font_shadow_color", Color(0.0, 0.0, 0.0, 0.75))
	_body_rtl.add_theme_constant_override("shadow_offset_x", 2)
	_body_rtl.add_theme_constant_override("shadow_offset_y", 2)
	text_row.add_child(_body_rtl)

	_indicator_label = Label.new()
	_indicator_label.text = "▼"
	_indicator_label.vertical_alignment = VERTICAL_ALIGNMENT_BOTTOM
	_indicator_label.add_theme_font_size_override("font_size", 22)
	_indicator_label.add_theme_color_override("font_color", UiStyle.COLOR_ACCENT)
	_indicator_label.mouse_filter = Control.MOUSE_FILTER_IGNORE
	text_row.add_child(_indicator_label)

	# 移动端触控工具条（11 按钮，全热区 >= 44pt）
	var toolbar := HBoxContainer.new()
	toolbar.alignment = BoxContainer.ALIGNMENT_END
	toolbar.add_theme_constant_override("separation", 8)
	toolbar.mouse_filter = Control.MOUSE_FILTER_STOP
	inner_vbox.add_child(toolbar)

	var defs: Array = [
		["qsave", "快存", func() -> void: quick_save_pressed.emit()],
		["qload", "快读", func() -> void: quick_load_pressed.emit()],
		["save", "存档", func() -> void: save_pressed.emit()],
		["load", "读档", func() -> void: load_pressed.emit()],
		["backlog", "履历", func() -> void: backlog_pressed.emit()],
		["rollback", "回退", func() -> void: rollback_pressed.emit()],
		["auto", "自动", func() -> void: auto_pressed.emit()],
		["skip", "快进", func() -> void: skip_pressed.emit()],
		["hide", "隐藏", func() -> void: hide_ui_pressed.emit()],
		["settings", "设置", func() -> void: settings_pressed.emit()],
		["title", "标题", func() -> void: title_pressed.emit()],
	]
	for item in defs:
		var btn := Button.new()
		btn.text = str(item[1])
		UiStyle.style_button(btn, 20, Vector2(82, 46))
		btn.size_flags_horizontal = Control.SIZE_EXPAND_FILL
		btn.pressed.connect(item[2])
		toolbar.add_child(btn)
		_tool_buttons[str(item[0])] = btn


## 严格从 Rust UiSnapshot 刷新对话框显示与打字机字符数（零本地状态副本）。
func apply_snapshot(snap: Dictionary, ui_hidden: bool) -> void:
	var dlg_visible: bool = bool(snap.get("dialogue_visible", false))
	var wait_state: String = str(snap.get("wait_state", ""))
	var text: String = str(snap.get("text", ""))
	var speaker: String = str(snap.get("speaker", ""))
	var vis_chars: int = int(snap.get("visible_chars", 0))
	var total_chars: int = int(snap.get("total_chars", 0))
	var play_mode: String = str(snap.get("play_mode", "normal"))
	var is_read: bool = bool(snap.get("is_read", false))
	var can_save: bool = bool(snap.get("can_save", false))
	var rollback_depth: int = int(snap.get("rollback_depth", 0))

	if ui_hidden:
		visible = false
		return

	visible = dlg_visible or (not text.is_empty()) or wait_state == "click"
	if not visible:
		return

	_speaker_panel.visible = not speaker.is_empty()
	_speaker_label.text = speaker

	if _body_rtl.text != text:
		_body_rtl.text = text
	# 严守红线：完全由 Rust UiSnapshot.visible_chars 驱动，绝不自建打字机计时器
	_body_rtl.visible_characters = maxi(0, vis_chars)
	_indicator_label.visible = (wait_state == "click") and (vis_chars >= total_chars)

	var tags: PackedStringArray = PackedStringArray()
	if play_mode == "auto":
		tags.push_back("[自动]")
	elif play_mode == "skip_read":
		tags.push_back("[已读快进]")
	elif play_mode == "skip_all":
		tags.push_back("[快进]")
	if is_read:
		tags.push_back("[已读]")
	_status_label.text = " ".join(tags)

	UiStyle.style_active_toggle(_tool_buttons["auto"], play_mode == "auto")
	UiStyle.style_active_toggle(_tool_buttons["skip"], play_mode == "skip_read" or play_mode == "skip_all")
	(_tool_buttons["save"] as Button).disabled = not can_save
	(_tool_buttons["qsave"] as Button).disabled = not can_save
	(_tool_buttons["rollback"] as Button).disabled = rollback_depth <= 1


func get_tool_button(key: String) -> Button:
	return _tool_buttons.get(key, null) as Button


func reset_button_focus() -> void:
	for key in _tool_buttons.keys():
		var b := _tool_buttons[key] as Button
		if b != null:
			b.release_focus()
			b.set_pressed_no_signal(false)
