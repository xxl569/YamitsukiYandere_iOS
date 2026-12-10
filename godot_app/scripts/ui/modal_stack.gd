extends Control
class_name ModalStack

## 单一互斥模态弹窗栈（固定槽位池、零运行时节点增删、打开防穿透并暂停自动/快进）。
##
## 包含 6 大业务面板 + BYOA 指引面板：
## - save_load: 6 槽/页（共 10 页 = 60 槽）
## - backlog:   16 槽/页（点击语音条 replay_voice）
## - settings:  音量/语速/肤色 + 无损「一键全解锁 CG/回想」开关
## - gallery:   12 槽/页 + 分类页签 + 大图查看器（复用 core.get_asset_texture，关窗清 texture=null）
## - recollection: 12 槽/页（26 组回想）
## - bgm:       12 槽/页（61 首 BGM 试听）
## - byoa:      缺包引导页

signal modal_state_changed(is_open: bool)
signal save_requested(slot: int)
signal load_requested(slot: int)
signal recollection_requested(memory_no: int)
signal retry_mount_requested

const SAVE_SLOTS_PER_PAGE := 6
const SAVE_TOTAL_PAGES := 10
const BACKLOG_SLOTS_PER_PAGE := 16
const GRID_SLOTS_PER_PAGE := 12

var _core: Object = null
var _audio_pool: Node = null
var _active_modal: String = ""
var _all_buttons: Array[BaseButton] = []

var _window_panel: PanelContainer
var _title_label: Label
var _close_btn: Button
var _body_host: Control

# 1. Save/Load 面板（固定 6 槽）
var _save_root: VBoxContainer
var _save_is_load_mode: bool = false
var _save_page: int = 0
var _save_page_lbl: Label
var _save_slot_btns: Array[Button] = []
var _save_slot_ids: Array[int] = []

# 2. Backlog 面板（固定 16 槽）
var _backlog_root: VBoxContainer
var _backlog_page: int = 0
var _backlog_page_lbl: Label
var _backlog_data: Array = []
var _backlog_rows: Array[HBoxContainer] = []
var _backlog_labels: Array[Label] = []
var _backlog_voice_btns: Array[Button] = []
var _backlog_voice_hexes: Array[String] = []

# 3. Settings 面板
var _settings_root: VBoxContainer
var _sl_master: HSlider
var _sl_bgm: HSlider
var _sl_se: HSlider
var _sl_voice: HSlider
var _sl_text_speed: HSlider
var _sl_auto_speed: HSlider
var _chk_skip_unread: CheckButton
var _opt_skin_tone: OptionButton
var _chk_unlock_all: CheckButton
var _settings_syncing: bool = false

# 4. Gallery 面板（固定 12 槽 + 大图查看器）
var _gallery_root: VBoxContainer
var _gallery_tab: String = "all"
var _gallery_page: int = 0
var _gallery_page_lbl: Label
var _gallery_tab_btns: Dictionary = {}
var _gallery_groups: Array = []
var _gallery_filtered: Array = []
var _gallery_cards: Array[Button] = []
var _gallery_thumbs: Array[TextureRect] = []
var _gallery_captions: Array[Label] = []
var _gallery_pending_hex: Dictionary = {} # slot_idx -> hex
var _cg_viewer_overlay: PanelContainer
var _cg_viewer_tex: TextureRect
var _cg_viewer_info: Label
var _cg_viewer_items: Array = []
var _cg_viewer_idx: int = 0
var _cg_viewer_pending_hex: String = ""

# 5. Recollection 面板（固定 12 槽）
var _recol_root: VBoxContainer
var _recol_page: int = 0
var _recol_page_lbl: Label
var _recol_list: Array = []
var _recol_btns: Array[Button] = []
var _recol_mem_ids: Array[int] = []

# 6. BGM 面板（固定 12 槽）
var _bgm_root: VBoxContainer
var _bgm_page: int = 0
var _bgm_page_lbl: Label
var _bgm_now_lbl: Label
var _bgm_list: Array = []
var _bgm_btns: Array[Button] = []
var _bgm_hexes: Array[String] = []

# 7. BYOA 引导面板
var _byoa_root: VBoxContainer
var _byoa_err_lbl: Label


func _ready() -> void:
	set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	mouse_filter = Control.MOUSE_FILTER_STOP
	visible = false

	# 全屏防穿透暗色遮罩
	var dim := ColorRect.new()
	dim.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	dim.color = Color(0.0, 0.0, 0.0, 0.68)
	dim.mouse_filter = Control.MOUSE_FILTER_STOP
	add_child(dim)

	# 居中主弹窗框架
	_window_panel = PanelContainer.new()
	_window_panel.anchor_left = 0.04
	_window_panel.anchor_right = 0.96
	_window_panel.anchor_top = 0.05
	_window_panel.anchor_bottom = 0.95
	_window_panel.add_theme_stylebox_override("panel", UiStyle.make_panel_style(UiStyle.COLOR_MODAL_BG, 16, 2))
	add_child(_window_panel)

	var root_vbox := VBoxContainer.new()
	root_vbox.add_theme_constant_override("separation", 10)
	_window_panel.add_child(root_vbox)

	# 顶栏：标题 + 关闭按钮
	var top_bar := HBoxContainer.new()
	root_vbox.add_child(top_bar)

	_title_label = Label.new()
	_title_label.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	_title_label.add_theme_font_size_override("font_size", 28)
	_title_label.add_theme_color_override("font_color", UiStyle.COLOR_ACCENT)
	top_bar.add_child(_title_label)

	_close_btn = Button.new()
	_close_btn.text = "关闭"
	UiStyle.style_button(_close_btn, 22, Vector2(104, 46))
	_close_btn.pressed.connect(close_all)
	top_bar.add_child(_close_btn)
	_all_buttons.push_back(_close_btn)

	_body_host = Control.new()
	_body_host.size_flags_vertical = Control.SIZE_EXPAND_FILL
	_body_host.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	root_vbox.add_child(_body_host)

	_build_save_load_panel()
	_build_backlog_panel()
	_build_settings_panel()
	_build_gallery_panel()
	_build_recollection_panel()
	_build_bgm_panel()
	_build_byoa_panel()
	_build_cg_viewer()


func _process(_delta: float) -> void:
	if not visible or _core == null:
		return
	if _active_modal == "gallery":
		# 补拉异步预取就绪的画廊缩略图与大图
		if not _gallery_pending_hex.is_empty():
			var keys: Array = _gallery_pending_hex.keys()
			var skin := _current_skin_tone()
			for slot_idx in keys:
				var hex: String = str(_gallery_pending_hex[slot_idx])
				var tex: Texture2D = _core.call("get_asset_texture", hex, skin)
				if tex != null:
					_gallery_thumbs[int(slot_idx)].texture = tex
					_gallery_pending_hex.erase(slot_idx)
		if _cg_viewer_overlay.visible and not _cg_viewer_pending_hex.is_empty():
			var big_tex: Texture2D = _core.call("get_asset_texture", _cg_viewer_pending_hex, _current_skin_tone())
			if big_tex != null:
				_cg_viewer_tex.texture = big_tex
				_cg_viewer_pending_hex = ""


func is_open() -> bool:
	return visible and not _active_modal.is_empty()


func get_active_modal_name() -> String:
	return _active_modal


func get_close_button() -> Button:
	return _close_btn


func get_unlock_all_checkbox() -> CheckButton:
	return _chk_unlock_all


## 供低内存回调或关窗立即释放全部画廊纹理引用。
func release_gallery_textures() -> void:
	_gallery_pending_hex.clear()
	_cg_viewer_pending_hex = ""
	for t in _gallery_thumbs:
		t.texture = null
	if _cg_viewer_tex != null:
		_cg_viewer_tex.texture = null
	if _cg_viewer_overlay != null:
		_cg_viewer_overlay.visible = false


func open_save_load(core: Object, is_load: bool) -> void:
	_prepare_open("save_load", core, null)
	_save_is_load_mode = is_load
	_title_label.text = "读取存档" if is_load else "保存进度"
	_save_root.visible = true
	_refresh_save_page()


func open_backlog(core: Object) -> void:
	_prepare_open("backlog", core, null)
	_title_label.text = "对话履历（点击语音按钮重播）"
	_backlog_root.visible = true
	_backlog_data = core.call("get_backlog")
	var total_pages := maxi(1, ceili(float(_backlog_data.size()) / float(BACKLOG_SLOTS_PER_PAGE)))
	_backlog_page = total_pages - 1
	_refresh_backlog_page()


func open_settings(core: Object) -> void:
	_prepare_open("settings", core, null)
	_title_label.text = "系统设置"
	_settings_root.visible = true
	_sync_settings_from_core()


func open_gallery(core: Object) -> void:
	_prepare_open("gallery", core, null)
	_title_label.text = "CG 画廊"
	_gallery_root.visible = true
	_gallery_groups = core.call("get_gallery_catalog")
	_gallery_tab = "all"
	_gallery_page = 0
	_rebuild_gallery_filter()
	_refresh_gallery_page()


func open_recollection(core: Object) -> void:
	_prepare_open("recollection", core, null)
	_title_label.text = "回想鉴赏"
	_recol_root.visible = true
	_recol_list = core.call("get_recollection_catalog")
	_recol_page = 0
	_refresh_recollection_page()


func open_bgm(core: Object, audio_pool: Node) -> void:
	_prepare_open("bgm", core, audio_pool)
	_title_label.text = "BGM 鉴赏室"
	_bgm_root.visible = true
	_bgm_list = core.call("get_bgm_catalog")
	_bgm_page = 0
	_refresh_bgm_page()


func open_byoa_guide(error_msg: String) -> void:
	_prepare_open("byoa", null, null)
	_title_label.text = "未检测到外置游戏资产（BYOA 导入指引）"
	_close_btn.visible = false
	_byoa_root.visible = true
	_byoa_err_lbl.text = "检测详情：" + error_msg


func close_all() -> void:
	var was_open := is_open()
	if _active_modal == "bgm" and _audio_pool != null:
		_audio_pool.call("stop_preview_bgm")
	release_gallery_textures()
	_hide_all_panels()
	_active_modal = ""
	visible = false
	_close_btn.visible = true
	for b in _all_buttons:
		b.release_focus()
	if was_open:
		modal_state_changed.emit(false)


func _prepare_open(modal_name: String, core: Object, audio_pool: Node) -> void:
	var was_open := is_open()
	if _active_modal == "gallery":
		release_gallery_textures()
	if _active_modal == "bgm" and _audio_pool != null:
		_audio_pool.call("stop_preview_bgm")
	_hide_all_panels()
	_core = core
	_audio_pool = audio_pool
	_active_modal = modal_name
	_close_btn.visible = true
	visible = true
	if not was_open:
		modal_state_changed.emit(true)


func _hide_all_panels() -> void:
	for p in [_save_root, _backlog_root, _settings_root, _gallery_root, _recol_root, _bgm_root, _byoa_root]:
		if p != null:
			p.visible = false
	if _cg_viewer_overlay != null:
		_cg_viewer_overlay.visible = false


# ==============================================================================
# 1. Save / Load（固定 6 槽/页）
# ==============================================================================
func _build_save_load_panel() -> void:
	_save_root = _make_full_vbox()
	var grid := GridContainer.new()
	grid.columns = 2
	grid.size_flags_vertical = Control.SIZE_EXPAND_FILL
	grid.add_theme_constant_override("h_separation", 14)
	grid.add_theme_constant_override("v_separation", 14)
	_save_root.add_child(grid)

	_save_slot_btns.resize(SAVE_SLOTS_PER_PAGE)
	_save_slot_ids.resize(SAVE_SLOTS_PER_PAGE)
	for i in range(SAVE_SLOTS_PER_PAGE):
		var btn := Button.new()
		UiStyle.style_button(btn, 20, Vector2(420, 118))
		btn.size_flags_horizontal = Control.SIZE_EXPAND_FILL
		btn.size_flags_vertical = Control.SIZE_EXPAND_FILL
		btn.alignment = HORIZONTAL_ALIGNMENT_LEFT
		btn.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
		btn.pressed.connect(_on_save_slot_clicked.bind(i))
		grid.add_child(btn)
		_save_slot_btns[i] = btn
		_save_slot_ids[i] = i + 1
		_all_buttons.push_back(btn)

	var pager := _make_pager(
		func() -> void:
			_save_page = maxi(0, _save_page - 1)
			_refresh_save_page(),
		func() -> void:
			_save_page = mini(SAVE_TOTAL_PAGES - 1, _save_page + 1)
			_refresh_save_page()
	)
	_save_page_lbl = pager["label"]
	_save_root.add_child(pager["bar"])


func _refresh_save_page() -> void:
	if _core == null:
		return
	var saves: Array = _core.call("list_saves")
	var by_slot: Dictionary = {}
	for s in saves:
		by_slot[int(s.get("slot", -1))] = s

	var base_slot := _save_page * SAVE_SLOTS_PER_PAGE + 1
	for i in range(SAVE_SLOTS_PER_PAGE):
		var slot_id := base_slot + i
		_save_slot_ids[i] = slot_id
		var btn := _save_slot_btns[i]
		if by_slot.has(slot_id):
			var info: Dictionary = by_slot[slot_id]
			var spk: String = str(info.get("speaker", ""))
			var prev: String = str(info.get("preview_text", ""))
			if prev.length() > 38:
				prev = prev.substr(0, 38) + "…"
			var chap: String = str(info.get("chapter_title", ""))
			btn.text = "槽位 %02d  %s\n%s%s" % [slot_id, chap, (spk + "：" if not spk.is_empty() else ""), prev]
			btn.disabled = false
		else:
			btn.text = "槽位 %02d\n（空存档）" % slot_id
			btn.disabled = _save_is_load_mode
	_save_page_lbl.text = "第 %d / %d 页" % [_save_page + 1, SAVE_TOTAL_PAGES]


func _on_save_slot_clicked(idx: int) -> void:
	var slot_id := _save_slot_ids[idx]
	if _save_is_load_mode:
		load_requested.emit(slot_id)
	else:
		save_requested.emit(slot_id)
		_refresh_save_page()


# ==============================================================================
# 2. Backlog（固定 16 槽/页）
# ==============================================================================
func _build_backlog_panel() -> void:
	_backlog_root = _make_full_vbox()
	var list_box := VBoxContainer.new()
	list_box.size_flags_vertical = Control.SIZE_EXPAND_FILL
	list_box.add_theme_constant_override("separation", 4)
	_backlog_root.add_child(list_box)

	_backlog_rows.resize(BACKLOG_SLOTS_PER_PAGE)
	_backlog_labels.resize(BACKLOG_SLOTS_PER_PAGE)
	_backlog_voice_btns.resize(BACKLOG_SLOTS_PER_PAGE)
	_backlog_voice_hexes.resize(BACKLOG_SLOTS_PER_PAGE)
	for i in range(BACKLOG_SLOTS_PER_PAGE):
		var row := HBoxContainer.new()
		row.add_theme_constant_override("separation", 10)
		list_box.add_child(row)

		var vbtn := Button.new()
		vbtn.text = "语音"
		UiStyle.style_button(vbtn, 16, Vector2(72, 28))
		vbtn.pressed.connect(_on_backlog_voice_clicked.bind(i))
		row.add_child(vbtn)
		_all_buttons.push_back(vbtn)

		var lbl := Label.new()
		lbl.size_flags_horizontal = Control.SIZE_EXPAND_FILL
		lbl.clip_text = true
		lbl.add_theme_font_size_override("font_size", 19)
		lbl.add_theme_color_override("font_color", UiStyle.COLOR_TEXT)
		row.add_child(lbl)

		_backlog_rows[i] = row
		_backlog_labels[i] = lbl
		_backlog_voice_btns[i] = vbtn
		_backlog_voice_hexes[i] = ""

	var pager := _make_pager(
		func() -> void:
			_backlog_page = maxi(0, _backlog_page - 1)
			_refresh_backlog_page(),
		func() -> void:
			var max_p := maxi(0, ceili(float(_backlog_data.size()) / float(BACKLOG_SLOTS_PER_PAGE)) - 1)
			_backlog_page = mini(max_p, _backlog_page + 1)
			_refresh_backlog_page()
	)
	_backlog_page_lbl = pager["label"]
	_backlog_root.add_child(pager["bar"])


func _refresh_backlog_page() -> void:
	var total := _backlog_data.size()
	var total_pages := maxi(1, ceili(float(total) / float(BACKLOG_SLOTS_PER_PAGE)))
	var start_idx := _backlog_page * BACKLOG_SLOTS_PER_PAGE
	for i in range(BACKLOG_SLOTS_PER_PAGE):
		var idx := start_idx + i
		if idx < total:
			var item: Dictionary = _backlog_data[idx]
			var spk: String = str(item.get("speaker", ""))
			var txt: String = str(item.get("text", "")).replace("\n", " ")
			var vhex: String = str(item.get("voice_raw_hex", ""))
			_backlog_rows[i].visible = true
			_backlog_labels[i].text = ("%s：%s" % [spk, txt]) if not spk.is_empty() else txt
			_backlog_voice_hexes[i] = vhex
			_backlog_voice_btns[i].visible = not vhex.is_empty()
		else:
			_backlog_rows[i].visible = false
			_backlog_voice_hexes[i] = ""
	_backlog_page_lbl.text = "共 %d 条 · 第 %d / %d 页" % [total, _backlog_page + 1, total_pages]


func _on_backlog_voice_clicked(slot_idx: int) -> void:
	if _core == null:
		return
	var hex := _backlog_voice_hexes[slot_idx]
	if not hex.is_empty():
		_core.call("replay_voice", hex)


# ==============================================================================
# 3. Settings（音量 / 速度 / 肤色 / 无损一键全解锁开关）
# ==============================================================================
func _build_settings_panel() -> void:
	_settings_root = _make_full_vbox()
	_settings_root.add_theme_constant_override("separation", 12)

	_sl_master = _add_slider_row(_settings_root, "主音量", 0, 100, func(v: float) -> void: _patch_setting("master_volume", int(v)))
	_sl_bgm = _add_slider_row(_settings_root, "BGM 音量", 0, 100, func(v: float) -> void: _patch_setting("bgm_volume", int(v)))
	_sl_se = _add_slider_row(_settings_root, "音效音量", 0, 100, func(v: float) -> void: _patch_setting("se_volume", int(v)))
	_sl_voice = _add_slider_row(_settings_root, "语音音量", 0, 100, func(v: float) -> void: _patch_setting("voice_volume", int(v)))
	_sl_text_speed = _add_slider_row(_settings_root, "文字显示速度（100=瞬显）", 1, 100, func(v: float) -> void: _patch_setting("text_speed", int(v)))
	_sl_auto_speed = _add_slider_row(_settings_root, "自动播放速度", 1, 100, func(v: float) -> void: _patch_setting("auto_speed", int(v)))

	var row_skin := HBoxContainer.new()
	_settings_root.add_child(row_skin)
	var lbl_skin := Label.new()
	lbl_skin.text = "肤色变体模式"
	lbl_skin.custom_minimum_size = Vector2(320, 44)
	lbl_skin.vertical_alignment = VERTICAL_ALIGNMENT_CENTER
	lbl_skin.add_theme_font_size_override("font_size", 22)
	row_skin.add_child(lbl_skin)

	_opt_skin_tone = OptionButton.new()
	_opt_skin_tone.custom_minimum_size = Vector2(260, 46)
	_opt_skin_tone.add_theme_font_size_override("font_size", 22)
	_opt_skin_tone.add_item("默认肤色 (0)", 0)
	_opt_skin_tone.add_item("白皙/差分 (1)", 1)
	_opt_skin_tone.add_item("小麦/差分 (2)", 2)
	_opt_skin_tone.item_selected.connect(func(idx: int) -> void: _patch_setting("skin_tone_mode", idx))
	row_skin.add_child(_opt_skin_tone)
	_all_buttons.push_back(_opt_skin_tone)

	_chk_skip_unread = CheckButton.new()
	_chk_skip_unread.text = "允许快进未读对白"
	_chk_skip_unread.custom_minimum_size = Vector2(360, 48)
	_chk_skip_unread.add_theme_font_size_override("font_size", 22)
	_chk_skip_unread.toggled.connect(func(on: bool) -> void: _patch_setting("skip_unread", on))
	_settings_root.add_child(_chk_skip_unread)
	_all_buttons.push_back(_chk_skip_unread)

	_chk_unlock_all = CheckButton.new()
	_chk_unlock_all.text = "一键全解锁 CG / 回想（无损开关，关闭后恢复真实解锁进度）"
	_chk_unlock_all.custom_minimum_size = Vector2(680, 52)
	_chk_unlock_all.add_theme_font_size_override("font_size", 22)
	_chk_unlock_all.add_theme_color_override("font_color", UiStyle.COLOR_ACCENT)
	_chk_unlock_all.toggled.connect(func(on: bool) -> void: _patch_setting("unlock_all_override", on))
	_settings_root.add_child(_chk_unlock_all)
	_all_buttons.push_back(_chk_unlock_all)


func _add_slider_row(parent: Control, label_text: String, min_v: float, max_v: float, cb: Callable) -> HSlider:
	var row := HBoxContainer.new()
	row.add_theme_constant_override("separation", 14)
	parent.add_child(row)

	var lbl := Label.new()
	lbl.text = label_text
	lbl.custom_minimum_size = Vector2(320, 40)
	lbl.vertical_alignment = VERTICAL_ALIGNMENT_CENTER
	lbl.add_theme_font_size_override("font_size", 21)
	row.add_child(lbl)

	var sl := HSlider.new()
	sl.min_value = min_v
	sl.max_value = max_v
	sl.step = 1.0
	sl.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	sl.custom_minimum_size = Vector2(360, 40)
	row.add_child(sl)

	var val_lbl := Label.new()
	val_lbl.custom_minimum_size = Vector2(64, 40)
	val_lbl.horizontal_alignment = HORIZONTAL_ALIGNMENT_RIGHT
	val_lbl.vertical_alignment = VERTICAL_ALIGNMENT_CENTER
	val_lbl.add_theme_font_size_override("font_size", 21)
	row.add_child(val_lbl)

	sl.value_changed.connect(func(v: float) -> void:
		val_lbl.text = str(int(v))
		if not _settings_syncing:
			cb.call(v)
	)
	return sl


func _sync_settings_from_core() -> void:
	if _core == null:
		return
	var snap: Dictionary = _core.call("get_ui_snapshot")
	var st: Dictionary = snap.get("settings", {})
	_settings_syncing = true
	_sl_master.value = float(int(st.get("master_volume", 100)))
	_sl_bgm.value = float(int(st.get("bgm_volume", 100)))
	_sl_se.value = float(int(st.get("se_volume", 100)))
	_sl_voice.value = float(int(st.get("voice_volume", 100)))
	_sl_text_speed.value = float(int(st.get("text_speed", 50)))
	_sl_auto_speed.value = float(int(st.get("auto_speed", 50)))
	_chk_skip_unread.button_pressed = bool(st.get("skip_unread", false))
	_opt_skin_tone.selected = clampi(int(st.get("skin_tone_mode", 0)), 0, 2)
	_chk_unlock_all.button_pressed = bool(snap.get("unlock_all_override", false))
	_settings_syncing = false


func _patch_setting(key: String, val: Variant) -> void:
	if _core == null or _settings_syncing:
		return
	var d: Dictionary = {}
	d[key] = val
	_core.call("set_settings", d)


func _current_skin_tone() -> int:
	if _core == null:
		return 0
	var snap: Dictionary = _core.call("get_ui_snapshot")
	var st: Dictionary = snap.get("settings", {})
	return clampi(int(st.get("skin_tone_mode", 0)), 0, 2)


# ==============================================================================
# 4. Gallery（固定 12 槽/页 + 分类页签 + 大图查看器）
# ==============================================================================
func _build_gallery_panel() -> void:
	_gallery_root = _make_full_vbox()

	var tab_bar := HBoxContainer.new()
	tab_bar.add_theme_constant_override("separation", 10)
	_gallery_root.add_child(tab_bar)
	for td in [["all", "全部"], ["ev", "事件 EV"], ["ic", "立绘 IC"], ["te", "特写 TE"]]:
		var btn := Button.new()
		btn.text = str(td[1])
		UiStyle.style_button(btn, 20, Vector2(128, 44))
		var tab_key: String = str(td[0])
		btn.pressed.connect(func() -> void:
			_gallery_tab = tab_key
			_gallery_page = 0
			_rebuild_gallery_filter()
			_refresh_gallery_page()
		)
		tab_bar.add_child(btn)
		_gallery_tab_btns[tab_key] = btn
		_all_buttons.push_back(btn)

	var grid := GridContainer.new()
	grid.columns = 4
	grid.size_flags_vertical = Control.SIZE_EXPAND_FILL
	grid.add_theme_constant_override("h_separation", 12)
	grid.add_theme_constant_override("v_separation", 12)
	_gallery_root.add_child(grid)

	_gallery_cards.resize(GRID_SLOTS_PER_PAGE)
	_gallery_thumbs.resize(GRID_SLOTS_PER_PAGE)
	_gallery_captions.resize(GRID_SLOTS_PER_PAGE)
	for i in range(GRID_SLOTS_PER_PAGE):
		var card := Button.new()
		UiStyle.style_button(card, 18, Vector2(240, 128))
		card.size_flags_horizontal = Control.SIZE_EXPAND_FILL
		card.size_flags_vertical = Control.SIZE_EXPAND_FILL
		card.pressed.connect(_on_gallery_card_clicked.bind(i))
		grid.add_child(card)

		var vbox := VBoxContainer.new()
		vbox.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
		vbox.offset_left = 6.0
		vbox.offset_right = -6.0
		vbox.offset_top = 6.0
		vbox.offset_bottom = -6.0
		vbox.mouse_filter = Control.MOUSE_FILTER_IGNORE
		card.add_child(vbox)

		var tex_rect := TextureRect.new()
		tex_rect.size_flags_vertical = Control.SIZE_EXPAND_FILL
		tex_rect.expand_mode = TextureRect.EXPAND_IGNORE_SIZE
		tex_rect.stretch_mode = TextureRect.STRETCH_KEEP_ASPECT_CENTERED
		tex_rect.mouse_filter = Control.MOUSE_FILTER_IGNORE
		vbox.add_child(tex_rect)

		var cap := Label.new()
		cap.horizontal_alignment = HORIZONTAL_ALIGNMENT_CENTER
		cap.add_theme_font_size_override("font_size", 16)
		cap.mouse_filter = Control.MOUSE_FILTER_IGNORE
		vbox.add_child(cap)

		_gallery_cards[i] = card
		_gallery_thumbs[i] = tex_rect
		_gallery_captions[i] = cap
		_all_buttons.push_back(card)

	var pager := _make_pager(
		func() -> void:
			_gallery_page = maxi(0, _gallery_page - 1)
			_refresh_gallery_page(),
		func() -> void:
			var max_p := maxi(0, ceili(float(_gallery_filtered.size()) / float(GRID_SLOTS_PER_PAGE)) - 1)
			_gallery_page = mini(max_p, _gallery_page + 1)
			_refresh_gallery_page()
	)
	_gallery_page_lbl = pager["label"]
	_gallery_root.add_child(pager["bar"])


func _rebuild_gallery_filter() -> void:
	_gallery_filtered.clear()
	for g in _gallery_groups:
		var cat: String = str(g.get("category", "other"))
		if _gallery_tab == "all" or cat == _gallery_tab:
			_gallery_filtered.push_back(g)
	for k in _gallery_tab_btns.keys():
		UiStyle.style_active_toggle(_gallery_tab_btns[k], k == _gallery_tab)


func _refresh_gallery_page() -> void:
	# 翻页先清空全部旧缩略图引用，严防滞留显存
	_gallery_pending_hex.clear()
	for t in _gallery_thumbs:
		t.texture = null

	var total := _gallery_filtered.size()
	var total_pages := maxi(1, ceili(float(total) / float(GRID_SLOTS_PER_PAGE)))
	var start_idx := _gallery_page * GRID_SLOTS_PER_PAGE
	var skin := _current_skin_tone()

	for i in range(GRID_SLOTS_PER_PAGE):
		var idx := start_idx + i
		var card := _gallery_cards[i]
		if idx < total:
			var g: Dictionary = _gallery_filtered[idx]
			var unlocked: bool = bool(g.get("unlocked", false))
			var gno: int = int(g.get("gallery_no", idx + 1))
			var ucnt: int = int(g.get("unlocked_count", 0))
			var tcnt: int = int(g.get("total_count", 0))
			card.visible = true
			card.disabled = not unlocked
			if unlocked:
				_gallery_captions[i].text = "CG #%02d (%d/%d)" % [gno, ucnt, tcnt]
				var items: Array = g.get("items", [])
				if not items.is_empty() and _core != null:
					var first_hex: String = str(items[0].get("asset_file_hex", ""))
					if not first_hex.is_empty():
						var tex: Texture2D = _core.call("get_asset_texture", first_hex, skin)
						if tex != null:
							_gallery_thumbs[i].texture = tex
						else:
							_gallery_pending_hex[i] = first_hex
			else:
				_gallery_captions[i].text = "CG #%02d 未解锁" % gno
		else:
			card.visible = false
	_gallery_page_lbl.text = "共 %d 组 · 第 %d / %d 页" % [total, _gallery_page + 1, total_pages]


func _on_gallery_card_clicked(slot_idx: int) -> void:
	var idx := _gallery_page * GRID_SLOTS_PER_PAGE + slot_idx
	if idx < 0 or idx >= _gallery_filtered.size():
		return
	var g: Dictionary = _gallery_filtered[idx]
	if not bool(g.get("unlocked", false)):
		return
	_cg_viewer_items.clear()
	for it in g.get("items", []):
		if bool(it.get("unlocked", false)) and not bool(it.get("is_am2", false)):
			_cg_viewer_items.push_back(it)
	if _cg_viewer_items.is_empty():
		return
	_cg_viewer_idx = 0
	_cg_viewer_overlay.visible = true
	_refresh_cg_viewer()


func _build_cg_viewer() -> void:
	_cg_viewer_overlay = PanelContainer.new()
	_cg_viewer_overlay.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	_cg_viewer_overlay.visible = false
	_cg_viewer_overlay.mouse_filter = Control.MOUSE_FILTER_STOP
	_cg_viewer_overlay.add_theme_stylebox_override("panel", UiStyle.make_panel_style(Color(0.02, 0.02, 0.03, 0.98), 0, 0))
	add_child(_cg_viewer_overlay)

	var vbox := VBoxContainer.new()
	vbox.add_theme_constant_override("separation", 8)
	_cg_viewer_overlay.add_child(vbox)

	_cg_viewer_tex = TextureRect.new()
	_cg_viewer_tex.size_flags_vertical = Control.SIZE_EXPAND_FILL
	_cg_viewer_tex.expand_mode = TextureRect.EXPAND_IGNORE_SIZE
	_cg_viewer_tex.stretch_mode = TextureRect.STRETCH_KEEP_ASPECT_CENTERED
	vbox.add_child(_cg_viewer_tex)

	var bar := HBoxContainer.new()
	bar.alignment = BoxContainer.ALIGNMENT_CENTER
	bar.add_theme_constant_override("separation", 18)
	vbox.add_child(bar)

	var btn_prev := Button.new()
	btn_prev.text = "上一张差分"
	UiStyle.style_button(btn_prev, 20, Vector2(150, 46))
	btn_prev.pressed.connect(func() -> void:
		if not _cg_viewer_items.is_empty():
			_cg_viewer_idx = (_cg_viewer_idx - 1 + _cg_viewer_items.size()) % _cg_viewer_items.size()
			_refresh_cg_viewer()
	)
	bar.add_child(btn_prev)
	_all_buttons.push_back(btn_prev)

	_cg_viewer_info = Label.new()
	_cg_viewer_info.add_theme_font_size_override("font_size", 22)
	bar.add_child(_cg_viewer_info)

	var btn_next := Button.new()
	btn_next.text = "下一张差分"
	UiStyle.style_button(btn_next, 20, Vector2(150, 46))
	btn_next.pressed.connect(func() -> void:
		if not _cg_viewer_items.is_empty():
			_cg_viewer_idx = (_cg_viewer_idx + 1) % _cg_viewer_items.size()
			_refresh_cg_viewer()
	)
	bar.add_child(btn_next)
	_all_buttons.push_back(btn_next)

	var btn_back := Button.new()
	btn_back.text = "返回画廊"
	UiStyle.style_button(btn_back, 20, Vector2(130, 46))
	btn_back.pressed.connect(func() -> void:
		_cg_viewer_tex.texture = null
		_cg_viewer_pending_hex = ""
		_cg_viewer_overlay.visible = false
	)
	bar.add_child(btn_back)
	_all_buttons.push_back(btn_back)


func _refresh_cg_viewer() -> void:
	if _core == null or _cg_viewer_items.is_empty():
		return
	var item: Dictionary = _cg_viewer_items[_cg_viewer_idx]
	var hex: String = str(item.get("asset_file_hex", ""))
	_cg_viewer_info.text = "差分 %d / %d" % [_cg_viewer_idx + 1, _cg_viewer_items.size()]
	var tex: Texture2D = _core.call("get_asset_texture", hex, _current_skin_tone())
	if tex != null:
		_cg_viewer_tex.texture = tex
		_cg_viewer_pending_hex = ""
	else:
		_cg_viewer_pending_hex = hex


# ==============================================================================
# 5. Recollection（固定 12 槽/页，26 组回想）
# ==============================================================================
func _build_recollection_panel() -> void:
	_recol_root = _make_full_vbox()
	var grid := GridContainer.new()
	grid.columns = 3
	grid.size_flags_vertical = Control.SIZE_EXPAND_FILL
	grid.add_theme_constant_override("h_separation", 12)
	grid.add_theme_constant_override("v_separation", 12)
	_recol_root.add_child(grid)

	_recol_btns.resize(GRID_SLOTS_PER_PAGE)
	_recol_mem_ids.resize(GRID_SLOTS_PER_PAGE)
	for i in range(GRID_SLOTS_PER_PAGE):
		var btn := Button.new()
		UiStyle.style_button(btn, 21, Vector2(280, 92))
		btn.size_flags_horizontal = Control.SIZE_EXPAND_FILL
		btn.size_flags_vertical = Control.SIZE_EXPAND_FILL
		btn.pressed.connect(func() -> void:
			var mid := _recol_mem_ids[i]
			if mid > 0:
				recollection_requested.emit(mid)
		)
		grid.add_child(btn)
		_recol_btns[i] = btn
		_recol_mem_ids[i] = -1
		_all_buttons.push_back(btn)

	var pager := _make_pager(
		func() -> void:
			_recol_page = maxi(0, _recol_page - 1)
			_refresh_recollection_page(),
		func() -> void:
			var max_p := maxi(0, ceili(float(_recol_list.size()) / float(GRID_SLOTS_PER_PAGE)) - 1)
			_recol_page = mini(max_p, _recol_page + 1)
			_refresh_recollection_page()
	)
	_recol_page_lbl = pager["label"]
	_recol_root.add_child(pager["bar"])


func _refresh_recollection_page() -> void:
	var total := _recol_list.size()
	var total_pages := maxi(1, ceili(float(total) / float(GRID_SLOTS_PER_PAGE)))
	var start_idx := _recol_page * GRID_SLOTS_PER_PAGE
	for i in range(GRID_SLOTS_PER_PAGE):
		var idx := start_idx + i
		var btn := _recol_btns[i]
		if idx < total:
			var item: Dictionary = _recol_list[idx]
			var mno: int = int(item.get("memory_no", idx + 1))
			var unlocked: bool = bool(item.get("unlocked", false))
			_recol_mem_ids[i] = mno
			btn.visible = true
			btn.disabled = not unlocked
			btn.text = ("回想 #%02d\n点击进入欣赏" % mno) if unlocked else ("回想 #%02d\n（未解锁）" % mno)
		else:
			btn.visible = false
			_recol_mem_ids[i] = -1
	_recol_page_lbl.text = "共 %d 组回想 · 第 %d / %d 页" % [total, _recol_page + 1, total_pages]


# ==============================================================================
# 6. BGM（固定 12 槽/页，61 首 BGM 试听）
# ==============================================================================
func _build_bgm_panel() -> void:
	_bgm_root = _make_full_vbox()

	var info_bar := HBoxContainer.new()
	_bgm_root.add_child(info_bar)

	_bgm_now_lbl = Label.new()
	_bgm_now_lbl.text = "当前试听：未播放"
	_bgm_now_lbl.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	_bgm_now_lbl.add_theme_font_size_override("font_size", 21)
	info_bar.add_child(_bgm_now_lbl)

	var stop_btn := Button.new()
	stop_btn.text = "停止试听"
	UiStyle.style_button(stop_btn, 20, Vector2(128, 44))
	stop_btn.pressed.connect(func() -> void:
		if _audio_pool != null:
			_audio_pool.call("stop_preview_bgm")
		_bgm_now_lbl.text = "当前试听：已停止"
	)
	info_bar.add_child(stop_btn)
	_all_buttons.push_back(stop_btn)

	var grid := GridContainer.new()
	grid.columns = 3
	grid.size_flags_vertical = Control.SIZE_EXPAND_FILL
	grid.add_theme_constant_override("h_separation", 12)
	grid.add_theme_constant_override("v_separation", 12)
	_bgm_root.add_child(grid)

	_bgm_btns.resize(GRID_SLOTS_PER_PAGE)
	_bgm_hexes.resize(GRID_SLOTS_PER_PAGE)
	for i in range(GRID_SLOTS_PER_PAGE):
		var btn := Button.new()
		UiStyle.style_button(btn, 19, Vector2(280, 76))
		btn.size_flags_horizontal = Control.SIZE_EXPAND_FILL
		btn.size_flags_vertical = Control.SIZE_EXPAND_FILL
		btn.pressed.connect(_on_bgm_slot_clicked.bind(i))
		grid.add_child(btn)
		_bgm_btns[i] = btn
		_bgm_hexes[i] = ""
		_all_buttons.push_back(btn)

	var pager := _make_pager(
		func() -> void:
			_bgm_page = maxi(0, _bgm_page - 1)
			_refresh_bgm_page(),
		func() -> void:
			var max_p := maxi(0, ceili(float(_bgm_list.size()) / float(GRID_SLOTS_PER_PAGE)) - 1)
			_bgm_page = mini(max_p, _bgm_page + 1)
			_refresh_bgm_page()
	)
	_bgm_page_lbl = pager["label"]
	_bgm_root.add_child(pager["bar"])


func _refresh_bgm_page() -> void:
	var total := _bgm_list.size()
	var total_pages := maxi(1, ceili(float(total) / float(GRID_SLOTS_PER_PAGE)))
	var start_idx := _bgm_page * GRID_SLOTS_PER_PAGE
	for i in range(GRID_SLOTS_PER_PAGE):
		var idx := start_idx + i
		var btn := _bgm_btns[i]
		if idx < total:
			var item: Dictionary = _bgm_list[idx]
			var bidx: int = int(item.get("index", idx + 1))
			var dname: String = str(item.get("display_name", "BGM %02d" % bidx))
			_bgm_hexes[i] = str(item.get("file_raw_hex", ""))
			btn.visible = true
			btn.text = "%02d. %s" % [bidx, dname]
		else:
			btn.visible = false
			_bgm_hexes[i] = ""
	_bgm_page_lbl.text = "共 %d 首 BGM · 第 %d / %d 页" % [total, _bgm_page + 1, total_pages]


func _on_bgm_slot_clicked(slot_idx: int) -> void:
	if _core == null or _audio_pool == null:
		return
	var hex := _bgm_hexes[slot_idx]
	if hex.is_empty():
		return
	if bool(_audio_pool.call("play_preview_bgm", _core, hex)):
		_bgm_now_lbl.text = "当前试听：" + _bgm_btns[slot_idx].text


# ==============================================================================
# 7. BYOA 缺包导入指引页
# ==============================================================================
func _build_byoa_panel() -> void:
	_byoa_root = _make_full_vbox()
	_byoa_root.add_theme_constant_override("separation", 18)

	var guide := Label.new()
	guide.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	guide.add_theme_font_size_override("font_size", 23)
	guide.text = (
		"本应用采用 BYOA 壳肉分离架构，壳包内不含任何游戏版权资产。\n\n"
		+ "请将正版 PC《病みつきヤンデレハーレム！(DL版)》汉化本体目录中的以下 9 个文件拷贝至设备：\n"
		+ "  • data00-00.dat ~ data05-00.dat\n"
		+ "  • data06-00.dat、data06-01.dat、system.dat\n\n"
		+ "支持放置路径（按优先级自动探测）：\n"
		+ "  1. iOS「文件」App → 本应用 Documents 根目录（user://）\n"
		+ "  2. user://game_data/\n"
		+ "  3. user://assets/\n"
	)
	_byoa_root.add_child(guide)

	_byoa_err_lbl = Label.new()
	_byoa_err_lbl.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_byoa_err_lbl.add_theme_font_size_override("font_size", 19)
	_byoa_err_lbl.add_theme_color_override("font_color", Color(1.0, 0.58, 0.58, 1.0))
	_byoa_root.add_child(_byoa_err_lbl)

	var retry := Button.new()
	retry.text = "重新检测并挂载资产"
	UiStyle.style_button(retry, 24, Vector2(300, 56))
	retry.pressed.connect(func() -> void: retry_mount_requested.emit())
	_byoa_root.add_child(retry)
	_all_buttons.push_back(retry)


func _make_full_vbox() -> VBoxContainer:
	var vb := VBoxContainer.new()
	vb.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	vb.visible = false
	vb.add_theme_constant_override("separation", 10)
	_body_host.add_child(vb)
	return vb


func _make_pager(on_prev: Callable, on_next: Callable) -> Dictionary:
	var bar := HBoxContainer.new()
	bar.alignment = BoxContainer.ALIGNMENT_CENTER
	bar.add_theme_constant_override("separation", 24)

	var prev_btn := Button.new()
	prev_btn.text = "上一页"
	UiStyle.style_button(prev_btn, 20, Vector2(128, 46))
	prev_btn.pressed.connect(on_prev)
	bar.add_child(prev_btn)
	_all_buttons.push_back(prev_btn)

	var lbl := Label.new()
	lbl.add_theme_font_size_override("font_size", 21)
	lbl.horizontal_alignment = HORIZONTAL_ALIGNMENT_CENTER
	lbl.custom_minimum_size = Vector2(240, 44)
	lbl.vertical_alignment = VERTICAL_ALIGNMENT_CENTER
	bar.add_child(lbl)

	var next_btn := Button.new()
	next_btn.text = "下一页"
	UiStyle.style_button(next_btn, 20, Vector2(128, 46))
	next_btn.pressed.connect(on_next)
	bar.add_child(next_btn)
	_all_buttons.push_back(next_btn)

	return {"bar": bar, "label": lbl}
