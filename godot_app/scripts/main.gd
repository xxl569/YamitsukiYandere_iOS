extends Control
class_name YamitsukiMain

## 《病みつきヤンデレハーレム！》主场景控制器（极薄无状态桥接层）。
##
## 严守蓝图第 7、9 节红线：
## - 黑底全屏 + AspectRatioContainer(16/9, FIT) 居中承载 1280x720 StageViewport；
## - MobileUiSafeArea 实时读取 DisplayServer.get_display_safe_area() 设安全边距；
## - 单一模态互斥 + 舞台手势（单指推进 / 双指或下滑或滚轮上滑回滚 / 长按 >=0.45s 临时快进）；
## - NOTIFICATION_APPLICATION_PAUSED 切后台自动切回 normal 并原子落盘 global.json；
## - 支持 --game-dir / --save-dir 与严格门控的 --debug-bridge + --script / --label 直跳。

const DEV_WINDOWS_RAW_DIR := "U:/anti/yz/raw_games/1"
const LONG_PRESS_SEC := 0.45
const SWIPE_ROLLBACK_PX := 80.0
const QUICK_SAVE_SLOT := 0

const DIRTY_STAGE := 1 << 0
const DIRTY_AM2 := 1 << 1
const DIRTY_TRANSITION := 1 << 2
const DIRTY_AUDIO := 1 << 3
const DIRTY_DIALOGUE := 1 << 4
const DIRTY_CHOICE := 1 << 5
const DIRTY_SKIN_RELOAD := 1 << 6

enum ScreenState {
	BYOA,
	TITLE,
	PLAYING,
}

@onready var stage_renderer: StageRenderer = $StageContainer/StageViewport
@onready var stage_input_catcher: Control = $StageInputCatcher
@onready var safe_area_margin: MarginContainer = $MobileUiSafeArea
@onready var title_overlay: TitleOverlay = $MobileUiSafeArea/TitleOverlay
@onready var dialogue_hud: DialogueHud = $MobileUiSafeArea/DialogueHud
@onready var choice_modal: ChoiceModal = $MobileUiSafeArea/ChoiceModal
@onready var modal_stack: ModalStack = $MobileUiSafeArea/ModalStack
@onready var audio_pool: AudioPool = $AudioPool

var core: Node = null
var _screen_state: int = ScreenState.BYOA
var _ui_hidden: bool = false
var _last_snapshot: Dictionary = {}

# 手势状态（单指推进 / 双指或下滑回滚 / 长按 >=0.45s 临时快进）
var _pointer_down: bool = false
var _pointer_down_pos: Vector2 = Vector2.ZERO
var _pointer_down_sec: float = 0.0
var _long_press_skipping: bool = false
var _gesture_consumed: bool = false
var _active_touches: Dictionary = {} # touch_index -> Vector2
var _multi_touch_latched: bool = false
var _suppress_next_mouse_release: bool = false

# 启动 CLI 参数
var _cli_game_dir: String = ""
var _cli_save_dir: String = ""
var _cli_debug_bridge: bool = false
var _cli_script: String = ""
var _cli_label: String = ""
var _auto_mount_disabled: bool = false


func _ready() -> void:
	_parse_cli_args()
	_apply_safe_area_margins()
	get_viewport().size_changed.connect(_apply_safe_area_margins)

	# 挂载 Rust 单例核心节点
	if ClassDB.class_exists("YamitsukiCore"):
		core = ClassDB.instantiate("YamitsukiCore")
		core.name = "YamitsukiCore"
		core.connect("runtime_error", _on_core_runtime_error)
		core.connect("recollection_ended", _on_recollection_ended)
		add_child(core)
	else:
		push_error("YamitsukiMain: 未找到 YamitsukiCore GDExtension 类")

	_wire_ui_signals()
	stage_input_catcher.gui_input.connect(_on_stage_gui_input)

	if not _auto_mount_disabled:
		try_auto_mount()


func _process(delta: float) -> void:
	if core == null or _screen_state == ScreenState.BYOA:
		return

	# 处理长按 >= 0.45s 临时快进
	if _pointer_down and not _gesture_consumed and _screen_state == ScreenState.PLAYING:
		if not modal_stack.is_open() and not choice_modal.visible and not _ui_hidden:
			_pointer_down_sec += delta
			if not _long_press_skipping and _pointer_down_sec >= LONG_PRESS_SEC:
				_long_press_skipping = true
				_gesture_consumed = true
				core.call("set_play_mode", "skip_all")

	var dirty: int = int(core.call("tick", delta))
	if dirty != 0:
		stage_renderer.sync_from_core(core, dirty)
		if (dirty & DIRTY_AUDIO) != 0:
			audio_pool.apply_ops(core)
		if (dirty & (DIRTY_DIALOGUE | DIRTY_CHOICE)) != 0 and _screen_state == ScreenState.PLAYING:
			_refresh_playing_ui()
	elif _screen_state == ScreenState.PLAYING:
		# 兜底检测主线正常播完（含通关/坏结局跳过 PC 问卷页自动回归原生标题页）
		var cur_snap: Dictionary = core.call("get_ui_snapshot")
		if str(cur_snap.get("wait_state", "")) == "ended" and not bool(cur_snap.get("in_recollection", false)):
			core.call("flush_global_save")
			_enter_title_state()


func _notification(what: int) -> void:
	if what == NOTIFICATION_APPLICATION_PAUSED or what == NOTIFICATION_APPLICATION_FOCUS_OUT:
		_cancel_long_press_skip()
		if core != null and _screen_state != ScreenState.BYOA:
			core.call("flush_global_save")
			if _screen_state == ScreenState.PLAYING:
				_refresh_playing_ui()
	elif what == NOTIFICATION_APPLICATION_FOCUS_IN:
		# 仅在尚未挂载的 BYOA 引导态切回前台时自动重扫外置资产，游戏中与标题页严禁重入挂载
		if _screen_state == ScreenState.BYOA and core != null and not _auto_mount_disabled:
			try_auto_mount()
	elif what == NOTIFICATION_OS_MEMORY_WARNING:
		if modal_stack != null:
			modal_stack.release_gallery_textures()
		if audio_pool != null:
			audio_pool.clear_se_cache()
		if core != null:
			core.call("notify_memory_warning")


## 按优先级自动探测并挂载 BYOA 游戏目录。
func try_auto_mount() -> bool:
	if core == null:
		modal_stack.open_byoa_guide("GDExtension 核心 YamitsukiCore 未加载")
		return false

	var save_dir := _cli_save_dir
	if save_dir.is_empty():
		save_dir = ProjectSettings.globalize_path("user://saves")
	DirAccess.make_dir_recursive_absolute(save_dir)

	var candidates: Array[String] = []
	if not _cli_game_dir.is_empty():
		candidates.push_back(_cli_game_dir)
	candidates.push_back(ProjectSettings.globalize_path("user://"))
	candidates.push_back(ProjectSettings.globalize_path("user://game_data"))
	candidates.push_back(ProjectSettings.globalize_path("user://assets"))
	if OS.get_name() == "Windows" and DirAccess.dir_exists_absolute(DEV_WINDOWS_RAW_DIR):
		candidates.push_back(DEV_WINDOWS_RAW_DIR)

	var last_err := "未找到有效游戏数据目录"
	for path in candidates:
		if path.is_empty() or not DirAccess.dir_exists_absolute(path):
			continue
		if not _dir_has_game_marker(path):
			continue
		var res: Dictionary = core.call("mount_game_dir_with_save", path, save_dir)
		if bool(res.get("ok", false)):
			# 若传入 --debug-bridge + --script，严格受控直跳调试脚本
			if _cli_debug_bridge and not _cli_script.is_empty():
				core.call("set_debug_mode", true)
				if bool(core.call("start_script_debug", _cli_script, _cli_label)):
					_enter_playing_state()
					return true
			_enter_title_state()
			return true
		last_err = str(res.get("error", last_err))

	# 所有候选均无完整封包时，返回 user:// 详尽缺包诊断供 BYOA 引导页显示
	var fallback_res: Dictionary = core.call("mount_game_dir_with_save", ProjectSettings.globalize_path("user://"), save_dir)
	if bool(fallback_res.get("ok", false)):
		_enter_title_state()
		return true
	last_err = str(fallback_res.get("error", last_err))

	_screen_state = ScreenState.BYOA
	title_overlay.visible = false
	dialogue_hud.visible = false
	choice_modal.visible = false
	modal_stack.open_byoa_guide(last_err)
	return false


func _dir_has_game_marker(root_dir: String) -> bool:
	var base := root_dir.rstrip("/\\")
	if _dir_contains_file_ci(base, "system.dat"):
		return true
	var d := DirAccess.open(base)
	if d == null:
		return false
	d.list_dir_begin()
	var sub_name := d.get_next()
	while not sub_name.is_empty():
		if d.current_is_dir() and not sub_name.begins_with("."):
			var lower_sub := sub_name.to_lower()
			if lower_sub == "game_data" or lower_sub == "assets":
				if _dir_contains_file_ci(base + "/" + sub_name, "system.dat"):
					d.list_dir_end()
					return true
		sub_name = d.get_next()
	d.list_dir_end()
	return false


func _dir_contains_file_ci(dir_path: String, target_lower: String) -> bool:
	var d := DirAccess.open(dir_path)
	if d == null:
		return false
	d.list_dir_begin()
	var fname := d.get_next()
	while not fname.is_empty():
		if not d.current_is_dir() and fname.to_lower() == target_lower:
			d.list_dir_end()
			return true
		fname = d.get_next()
	d.list_dir_end()
	return false


func enter_title_screen() -> void:
	_enter_title_state()


func start_new_game_flow() -> void:
	if core == null:
		return
	modal_stack.close_all()
	audio_pool.stop_all()
	if bool(core.call("start_new_game")):
		_enter_playing_state()


func enter_recollection_flow(memory_no: int) -> void:
	if core == null:
		return
	modal_stack.close_all()
	audio_pool.stop_all()
	if bool(core.call("enter_recollection", memory_no)):
		_enter_playing_state()


func _enter_title_state() -> void:
	_cancel_long_press_skip()
	modal_stack.close_all()
	audio_pool.stop_all()
	stage_renderer.clear_stage()
	_ui_hidden = false
	_screen_state = ScreenState.TITLE
	if core != null:
		core.call("reset_game")
		core.call("start_title_am2", "TitleBG.am2")
		var saves: Array = core.call("list_saves")
		title_overlay.set_continue_enabled(not saves.is_empty())
	title_overlay.visible = true
	dialogue_hud.visible = false
	choice_modal.visible = false


func _enter_playing_state() -> void:
	_cancel_long_press_skip()
	modal_stack.close_all()
	_ui_hidden = false
	_screen_state = ScreenState.PLAYING
	title_overlay.visible = false
	stage_renderer.clear_stage()
	# 首帧立刻推进一次让脚本启动画面与对白同步出来
	var dirty: int = int(core.call("tick", 0.016))
	stage_renderer.sync_from_core(core, dirty)
	if (dirty & DIRTY_AUDIO) != 0:
		audio_pool.apply_ops(core)
	_refresh_playing_ui()


func _refresh_playing_ui() -> void:
	if core == null:
		return
	_last_snapshot = core.call("get_ui_snapshot")
	# 主线播完（含通关片尾跳回标题/跳过 PC 问卷页）自动原子落盘并回归原生标题页
	if str(_last_snapshot.get("wait_state", "")) == "ended" and not bool(_last_snapshot.get("in_recollection", false)):
		core.call("flush_global_save")
		_enter_title_state()
		return
	var choices: Array = _last_snapshot.get("choices", [])
	choice_modal.apply_choices(choices)
	dialogue_hud.apply_snapshot(_last_snapshot, _ui_hidden or choice_modal.visible)


func _wire_ui_signals() -> void:
	title_overlay.start_new_pressed.connect(start_new_game_flow)
	title_overlay.continue_pressed.connect(_on_continue_latest_save)
	title_overlay.open_load_pressed.connect(func() -> void: modal_stack.open_save_load(core, true))
	title_overlay.open_gallery_pressed.connect(func() -> void: modal_stack.open_gallery(core))
	title_overlay.open_recollection_pressed.connect(func() -> void: modal_stack.open_recollection(core))
	title_overlay.open_bgm_pressed.connect(func() -> void: modal_stack.open_bgm(core, audio_pool))
	title_overlay.open_settings_pressed.connect(func() -> void: modal_stack.open_settings(core))

	dialogue_hud.quick_save_pressed.connect(func() -> void:
		if core != null:
			core.call("save_slot", QUICK_SAVE_SLOT)
	)
	dialogue_hud.quick_load_pressed.connect(func() -> void:
		if core != null and bool(core.call("load_slot", QUICK_SAVE_SLOT)):
			_after_restore_sync()
	)
	dialogue_hud.save_pressed.connect(func() -> void: modal_stack.open_save_load(core, false))
	dialogue_hud.load_pressed.connect(func() -> void: modal_stack.open_save_load(core, true))
	dialogue_hud.backlog_pressed.connect(func() -> void: modal_stack.open_backlog(core))
	dialogue_hud.rollback_pressed.connect(_do_rollback)
	dialogue_hud.auto_pressed.connect(_toggle_auto_mode)
	dialogue_hud.skip_pressed.connect(_toggle_skip_mode)
	dialogue_hud.hide_ui_pressed.connect(func() -> void:
		_ui_hidden = true
		_refresh_playing_ui()
	)
	dialogue_hud.settings_pressed.connect(func() -> void: modal_stack.open_settings(core))
	dialogue_hud.title_pressed.connect(_enter_title_state)

	choice_modal.choice_selected.connect(func(idx: int) -> void:
		if core != null and bool(core.call("on_choice_selected", idx)):
			var dirty: int = int(core.call("tick", 0.016))
			stage_renderer.sync_from_core(core, dirty)
			if (dirty & DIRTY_AUDIO) != 0:
				audio_pool.apply_ops(core)
			_refresh_playing_ui()
	)

	modal_stack.modal_state_changed.connect(_on_modal_state_changed)
	modal_stack.save_requested.connect(func(slot: int) -> void:
		if core != null:
			core.call("save_slot", slot)
	)
	modal_stack.load_requested.connect(func(slot: int) -> void:
		if core != null and bool(core.call("load_slot", slot)):
			modal_stack.close_all()
			_screen_state = ScreenState.PLAYING
			title_overlay.visible = false
			_after_restore_sync()
	)
	modal_stack.recollection_requested.connect(enter_recollection_flow)
	modal_stack.retry_mount_requested.connect(try_auto_mount)


func _on_continue_latest_save() -> void:
	if core == null:
		return
	var saves: Array = core.call("list_saves")
	if saves.is_empty():
		return
	var latest_slot: int = int(saves[0].get("slot", 0))
	var latest_ts: int = int(saves[0].get("saved_at_unix", 0))
	for s in saves:
		var ts: int = int(s.get("saved_at_unix", 0))
		if ts >= latest_ts:
			latest_ts = ts
			latest_slot = int(s.get("slot", latest_slot))
	if bool(core.call("load_slot", latest_slot)):
		_screen_state = ScreenState.PLAYING
		title_overlay.visible = false
		_after_restore_sync()


func _after_restore_sync() -> void:
	_cancel_long_press_skip()
	_ui_hidden = false
	var dirty: int = int(core.call("tick", 0.0))
	stage_renderer.sync_from_core(core, dirty | DIRTY_STAGE | DIRTY_TRANSITION | DIRTY_AM2)
	audio_pool.apply_ops(core)
	_refresh_playing_ui()


func _on_modal_state_changed(is_open: bool) -> void:
	_cancel_long_press_skip()
	if is_open:
		if core != null and _screen_state == ScreenState.PLAYING:
			core.call("set_play_mode", "normal")
			_refresh_playing_ui()
	else:
		dialogue_hud.reset_button_focus()
		title_overlay.reset_button_focus()
		if _screen_state == ScreenState.PLAYING:
			_refresh_playing_ui()


func _toggle_auto_mode() -> void:
	if core == null or modal_stack.is_open() or choice_modal.visible:
		return
	var cur: String = str(core.call("get_ui_snapshot").get("play_mode", "normal"))
	core.call("set_play_mode", "normal" if cur == "auto" else "auto")
	_refresh_playing_ui()


func _toggle_skip_mode() -> void:
	if core == null or modal_stack.is_open() or choice_modal.visible:
		return
	var snap: Dictionary = core.call("get_ui_snapshot")
	var cur: String = str(snap.get("play_mode", "normal"))
	if cur == "skip_read" or cur == "skip_all":
		core.call("set_play_mode", "normal")
	else:
		var st: Dictionary = snap.get("settings", {})
		var skip_unread: bool = bool(st.get("skip_unread", false))
		core.call("set_play_mode", "skip_all" if skip_unread else "skip_read")
	_refresh_playing_ui()


func _do_rollback() -> void:
	if core == null or modal_stack.is_open() or choice_modal.visible:
		return
	if bool(core.call("rollback_step")):
		_after_restore_sync()


func _on_stage_gui_input(event: InputEvent) -> void:
	if _screen_state != ScreenState.PLAYING or core == null:
		return
	if modal_stack.is_open() or choice_modal.visible:
		return

	# 双指触控回滚（多指锁存防穿透：直至全部手指离屏且吞掉末指模拟鼠标释放前，一律禁止推进）
	if event is InputEventScreenTouch:
		var te := event as InputEventScreenTouch
		if te.pressed:
			_active_touches[te.index] = te.position
			if _active_touches.size() >= 2:
				_pointer_down = false
				_cancel_long_press_skip()
				_gesture_consumed = true
				if not _multi_touch_latched:
					_multi_touch_latched = true
					_suppress_next_mouse_release = true
					_do_rollback()
		else:
			_active_touches.erase(te.index)
			if _active_touches.is_empty() and _multi_touch_latched:
				_multi_touch_latched = false
				_suppress_next_mouse_release = true
				_pointer_down = false
				_gesture_consumed = false
		return

	# 滚轮上滑回滚 / 左键单指轻点与长按快进与下滑回滚
	if event is InputEventMouseButton:
		var mb := event as InputEventMouseButton
		if mb.button_index == MOUSE_BUTTON_WHEEL_UP and mb.pressed:
			_do_rollback()
			return
		if mb.button_index == MOUSE_BUTTON_LEFT:
			if mb.pressed:
				if _multi_touch_latched or _active_touches.size() >= 2:
					return
				_suppress_next_mouse_release = false
				_pointer_down = true
				_pointer_down_pos = mb.position
				_pointer_down_sec = 0.0
				_gesture_consumed = false
			else:
				if _multi_touch_latched or _suppress_next_mouse_release or not _pointer_down:
					if not _multi_touch_latched and _active_touches.is_empty():
						_suppress_next_mouse_release = false
					_cancel_long_press_skip()
					_pointer_down = false
					_gesture_consumed = false
					return
				var was_long := _long_press_skipping
				_cancel_long_press_skip()
				if not was_long and not _gesture_consumed:
					var dy := mb.position.y - _pointer_down_pos.y
					if dy >= SWIPE_ROLLBACK_PX:
						_do_rollback()
					elif _ui_hidden:
						_ui_hidden = false
						_refresh_playing_ui()
					else:
						core.call("on_stage_tap")
						var dirty: int = int(core.call("tick", 0.016))
						stage_renderer.sync_from_core(core, dirty)
						if (dirty & DIRTY_AUDIO) != 0:
							audio_pool.apply_ops(core)
						_refresh_playing_ui()
				_pointer_down = false
				_gesture_consumed = false


func _cancel_long_press_skip() -> void:
	if _long_press_skipping and core != null:
		core.call("set_play_mode", "normal")
	_long_press_skipping = false
	_pointer_down_sec = 0.0


func _on_recollection_ended() -> void:
	_enter_title_state()
	modal_stack.open_recollection(core)


func _on_core_runtime_error(msg: String) -> void:
	push_error("YamitsukiCore runtime_error: " + msg)


func _apply_safe_area_margins() -> void:
	if safe_area_margin == null:
		return
	var win_size := Vector2(DisplayServer.window_get_size())
	var safe := Rect2(DisplayServer.get_display_safe_area())
	if win_size.x <= 0.0 or win_size.y <= 0.0 or safe.size.x <= 0.0 or safe.size.y <= 0.0:
		return
	var vp_size := get_viewport_rect().size
	if vp_size.x <= 0.0 or vp_size.y <= 0.0:
		vp_size = Vector2(1280.0, 720.0)
	var scale_x := vp_size.x / win_size.x
	var scale_y := vp_size.y / win_size.y
	var ml := maxi(0, int(round(safe.position.x * scale_x)))
	var mt := maxi(0, int(round(safe.position.y * scale_y)))
	var mr := maxi(0, int(round((win_size.x - safe.end.x) * scale_x)))
	var mb := maxi(0, int(round((win_size.y - safe.end.y) * scale_y)))
	safe_area_margin.add_theme_constant_override("margin_left", ml)
	safe_area_margin.add_theme_constant_override("margin_top", mt)
	safe_area_margin.add_theme_constant_override("margin_right", mr)
	safe_area_margin.add_theme_constant_override("margin_bottom", mb)


func _parse_cli_args() -> void:
	var args := OS.get_cmdline_user_args()
	if args.is_empty():
		args = OS.get_cmdline_args()
	var i := 0
	while i < args.size():
		var a: String = args[i]
		if a.begins_with("--game-dir="):
			_cli_game_dir = a.substr("--game-dir=".length())
		elif a == "--game-dir" and i + 1 < args.size():
			i += 1
			_cli_game_dir = args[i]
		elif a.begins_with("--save-dir="):
			_cli_save_dir = a.substr("--save-dir=".length())
		elif a == "--save-dir" and i + 1 < args.size():
			i += 1
			_cli_save_dir = args[i]
		elif a == "--debug-bridge":
			_cli_debug_bridge = true
		elif a.begins_with("--script="):
			_cli_script = a.substr("--script=".length())
		elif a == "--script" and i + 1 < args.size():
			i += 1
			_cli_script = args[i]
		elif a.begins_with("--label="):
			_cli_label = a.substr("--label=".length())
		elif a == "--label" and i + 1 < args.size():
			i += 1
			_cli_label = args[i]
		elif a == "--no-auto-mount":
			_auto_mount_disabled = true
		i += 1
