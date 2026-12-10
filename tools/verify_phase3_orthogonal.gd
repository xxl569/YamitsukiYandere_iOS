extends SceneTree

## Phase 3 Batch B 实窗口正交自动化验收脚本。
##
## 双层防挂死红线：
## - 内部硬兜底 50s 自动 quit(124)；
## - 任意断言失败打印 [PHASE3_VERIFY][FAIL] 并立刻显式 quit(1)，禁用裸 assert()。

const RAW_GAME_DIR := "U:/anti/yz/raw_games/1"
const VERIFY_OUT_DIR := "U:/anti/yz/temp/verify_phase3"
const VERIFY_SAVE_DIR := "U:/anti/yz/temp/verify_phase3/saves"
const MAX_GPU_BYTES := 192 * 1024 * 1024
const MAX_AM2_BYTES := 32 * 1024 * 1024

var _elapsed: float = 0.0
var _started: bool = false
var _finished: bool = false
var _runtime_errors: Array[String] = []


func _fail(reason: String) -> void:
	printerr("[PHASE3_VERIFY][FAIL] " + reason)
	_finished = true
	quit(1)


func _process(delta: float) -> bool:
	_elapsed += delta
	if _elapsed > 50.0 and not _finished:
		printerr("[PHASE3_VERIFY][TIMEOUT] 内部 50s 兜底超时触发")
		_finished = true
		quit(124)
		return true

	if not _started:
		_started = true
		_run_all.call_deferred()
	return false


func _wait_frames(n: int) -> void:
	for _i in range(n):
		await process_frame


func _click_pos(pos: Vector2) -> void:
	var ev_move := InputEventMouseMotion.new()
	ev_move.position = pos
	ev_move.global_position = pos
	Input.parse_input_event(ev_move)
	await process_frame

	var ev_down := InputEventMouseButton.new()
	ev_down.button_index = MOUSE_BUTTON_LEFT
	ev_down.pressed = true
	ev_down.position = pos
	ev_down.global_position = pos
	Input.parse_input_event(ev_down)
	await process_frame

	var ev_up := InputEventMouseButton.new()
	ev_up.button_index = MOUSE_BUTTON_LEFT
	ev_up.pressed = false
	ev_up.position = pos
	ev_up.global_position = pos
	Input.parse_input_event(ev_up)
	await _wait_frames(2)


func _click_control(ctrl: Control) -> void:
	var rect := ctrl.get_global_rect()
	await _click_pos(rect.position + rect.size * 0.5)


func _capture_png(filename: String) -> void:
	await _wait_frames(2)
	var img: Image = root.get_texture().get_image()
	if img == null or img.is_empty():
		_fail("截屏失败（Image 为空）: " + filename)
		return
	var full_path := VERIFY_OUT_DIR + "/" + filename
	var err := img.save_png(full_path)
	if err != OK:
		_fail("保存 PNG 失败 (%d): %s" % [err, full_path])
		return
	if not FileAccess.file_exists(full_path):
		_fail("截屏文件未落盘: " + full_path)
		return


func _run_all() -> void:
	DirAccess.make_dir_recursive_absolute(VERIFY_OUT_DIR)
	DirAccess.make_dir_recursive_absolute(VERIFY_SAVE_DIR)
	# 清理旧临时存档，确保自然解锁起点干净
	var d := DirAccess.open(VERIFY_SAVE_DIR)
	if d != null:
		d.list_dir_begin()
		var f := d.get_next()
		while not f.is_empty():
			if not d.current_is_dir():
				d.remove(f)
			f = d.get_next()
		d.list_dir_end()

	# 加载并挂载主场景 Main.tscn
	var packed: PackedScene = load("res://scenes/Main.tscn")
	if packed == null:
		_fail("加载 res://scenes/Main.tscn 失败")
		return
	var main: YamitsukiMain = packed.instantiate() as YamitsukiMain
	if main == null:
		_fail("实例化 Main.tscn 失败")
		return
	main._cli_game_dir = RAW_GAME_DIR
	main._cli_save_dir = VERIFY_SAVE_DIR
	root.add_child(main)
	await _wait_frames(4)

	var core: Node = main.core
	if core == null:
		_fail("Main 未成功初始化 YamitsukiCore")
		return
	core.connect("runtime_error", func(msg: String) -> void:
		_runtime_errors.push_back(msg)
	)

	# ==========================================================================
	# 1. 标题页 TitleBG.am2 实渲染 20+ 帧 + 截图 01_title_am2.png
	# ==========================================================================
	if not main.title_overlay.visible:
		_fail("自动挂载后未进入标题页 TitleOverlay")
		return
	await _wait_frames(24)
	var am2_slot0: TextureRect = main.stage_renderer.get_node("StageViewportContainer/StageSubViewport/Am2Layer/Am2Slot0")
	if am2_slot0.texture == null or not (am2_slot0.texture is ImageTexture):
		_fail("标题页 TitleBG.am2 未绑定有效 ImageTexture")
		return
	if am2_slot0.texture.get_width() != 1280 or am2_slot0.texture.get_height() != 720:
		_fail("TitleBG.am2 尺寸异常: %dx%d" % [am2_slot0.texture.get_width(), am2_slot0.texture.get_height()])
		return
	await _capture_png("01_title_am2.png")
	if _finished: return
	print("[PHASE3_VERIFY][OK] 1. TitleBG.am2 24帧渲染 + 01_title_am2.png")

	# ==========================================================================
	# 2. 主线 seen1000.sdt 推进 + 打字机首击补全次击翻页 + 截图 02_dialogue_stage.png
	# ==========================================================================
	# 设适中打字机速度确保首帧不全显
	core.call("set_settings", {"text_speed": 25})
	await _click_control(main.title_overlay.get_menu_button("start"))
	await _wait_frames(4)
	if main.title_overlay.visible:
		_fail("点击开始新游戏后标题页未隐藏")
		return

	# 等待抵达首个有效对白安全点（字数 >= 6）
	var snap: Dictionary = {}
	for _step in range(180):
		await _wait_frames(1)
		snap = core.call("get_ui_snapshot")
		if str(snap.get("wait_state", "")) == "click" and int(snap.get("total_chars", 0)) >= 6:
			break
		if str(snap.get("wait_state", "")) == "click":
			await _click_pos(Vector2(640, 260))

	if str(snap.get("wait_state", "")) != "click" or int(snap.get("total_chars", 0)) < 6:
		_fail("seen1000.sdt 未抵达有效对白安全点: " + str(snap))
		return

	# 先把当前句播完翻入下一句，验证新句首帧 visible_chars < total_chars
	if int(snap.get("visible_chars", 0)) < int(snap.get("total_chars", 0)):
		await _click_pos(Vector2(640, 260)) # 补全
	await _click_pos(Vector2(640, 260)) # 翻页进入新句
	# 等待新句到达 click 态（单帧内未全显）
	var new_snap: Dictionary = {}
	for _k in range(120):
		new_snap = core.call("get_ui_snapshot")
		if str(new_snap.get("wait_state", "")) == "click" and int(new_snap.get("total_chars", 0)) >= 6:
			break
		await _wait_frames(1)

	var line_msg_idx: int = int(new_snap.get("msg_idx", -1))
	var line_total: int = int(new_snap.get("total_chars", 0))
	var line_vis_before: int = int(new_snap.get("visible_chars", 0))
	if line_vis_before >= line_total:
		# 若恰好已播完，再翻一句立即在同帧校验
		await _click_pos(Vector2(640, 260))
		new_snap = core.call("get_ui_snapshot")
		line_msg_idx = int(new_snap.get("msg_idx", -1))
		line_total = int(new_snap.get("total_chars", 0))
		line_vis_before = int(new_snap.get("visible_chars", 0))
	if line_vis_before >= line_total:
		_fail("新句打字机未处于渐进揭示状态: vis=%d total=%d" % [line_vis_before, line_total])
		return

	# 首击舞台：必须补全整句且不翻页
	await _click_pos(Vector2(640, 260))
	var snap_after_tap1: Dictionary = core.call("get_ui_snapshot")
	if int(snap_after_tap1.get("msg_idx", -2)) != line_msg_idx:
		_fail("首击打字机误提前翻页: before=%d after=%d" % [line_msg_idx, int(snap_after_tap1.get("msg_idx", -2))])
		return
	if int(snap_after_tap1.get("visible_chars", 0)) != line_total:
		_fail("首击未补全整句: vis=%d total=%d" % [int(snap_after_tap1.get("visible_chars", 0)), line_total])
		return

	# 截取清晰完整的对白+舞台实窗口截图
	await _capture_png("02_dialogue_stage.png")
	if _finished: return

	# 次击舞台：已全显，必须推进翻页
	await _click_pos(Vector2(640, 260))
	await _wait_frames(4)
	var snap_after_tap2: Dictionary = core.call("get_ui_snapshot")
	var advanced := int(snap_after_tap2.get("msg_idx", -1)) != line_msg_idx or str(snap_after_tap2.get("wait_state", "")) != "click"
	if not advanced:
		_fail("次击舞台未推进翻页: msg_idx 仍为 %d" % line_msg_idx)
		return
	print("[PHASE3_VERIFY][OK] 2. 打字机首击补全(vis %d->%d)次击翻页 + 02_dialogue_stage.png" % [line_vis_before, line_total])

	# 继续快进推进到首个“背景 + 人物立绘”双活跃实景句（校验背景 pos=(0,0) 满屏居中 + 立绘清晰可见）
	core.call("set_settings", {"text_speed": 100})
	var found_bg_and_char := false
	for _c in range(600):
		var csnap: Dictionary = core.call("get_ui_snapshot")
		var cws: String = str(csnap.get("wait_state", ""))
		var cm: Dictionary = core.call("get_debug_metrics")
		if cws == "click" and int(cm.get("active_obj_count", 0)) >= 2 and not str(csnap.get("speaker", "")).is_empty():
			found_bg_and_char = true
			break
		if cws == "click":
			core.call("on_stage_tap")
			core.call("on_stage_tap")
		await _wait_frames(1)
	if not found_bg_and_char:
		_fail("未能推进到背景+立绘双活跃实景对白句")
		return
	await _wait_frames(8)
	await _capture_png("04_classroom_sprite.png")
	if _finished: return
	print("[PHASE3_VERIFY][OK] 2b. 背景+立绘双活跃实景渲染截屏 + 04_classroom_sprite.png")

	# 推进 2 句保证有履历与回滚深度
	for _m in range(80):
		await _wait_frames(1)
		var s := core.call("get_ui_snapshot") as Dictionary
		if str(s.get("wait_state", "")) == "click" and int(s.get("rollback_depth", 0)) >= 2:
			break
		if str(s.get("wait_state", "")) == "click":
			await _click_pos(Vector2(640, 260))

	# ==========================================================================
	# 3. 模态互斥、防穿透、无损 unlock_all_override 切换 + 截图 03_gallery_modal.png
	# ==========================================================================
	# 先开启自动模式，验证点开履历/设置/存档时自动暂停切回 normal 且底层点击被彻底拦截
	await _click_control(main.dialogue_hud.get_tool_button("auto"))
	if str(core.call("get_ui_snapshot").get("play_mode", "")) != "auto":
		_fail("点击工具条[自动]后 play_mode 未切为 auto")
		return

	var msg_before_modal: int = int(core.call("get_ui_snapshot").get("msg_idx", -1))
	await _click_control(main.dialogue_hud.get_tool_button("backlog"))
	if main.modal_stack.get_active_modal_name() != "backlog":
		_fail("点击工具条[履历]未打开 BacklogModal")
		return
	if str(core.call("get_ui_snapshot").get("play_mode", "")) != "normal":
		_fail("打开履历弹窗未自动暂停 auto 模式")
		return
	# 弹窗期间点击底层舞台区域：严禁穿透推进剧情
	await _click_pos(Vector2(640, 260))
	if int(core.call("get_ui_snapshot").get("msg_idx", -2)) != msg_before_modal:
		_fail("履历弹窗期间点击底层舞台发生事件穿透！")
		return
	await _click_control(main.modal_stack.get_close_button())
	if main.modal_stack.is_open():
		_fail("点击关闭按钮后履历弹窗未关闭")
		return

	# 点开存档弹窗验证互斥与防穿透
	await _click_control(main.dialogue_hud.get_tool_button("save"))
	if main.modal_stack.get_active_modal_name() != "save_load":
		_fail("点击工具条[存档]未打开 SaveLoadModal")
		return
	await _click_pos(Vector2(640, 260))
	if int(core.call("get_ui_snapshot").get("msg_idx", -2)) != msg_before_modal:
		_fail("存档弹窗期间点击底层舞台发生事件穿透！")
		return
	await _click_control(main.modal_stack.get_close_button())

	# 打开设置弹窗：校验 unlock_all_override 无损 true -> false 切换
	var gal_before: Array = core.call("get_gallery_catalog")
	var rec_before: Array = core.call("get_recollection_catalog")
	var nat_gal_unlocked := 0
	for g in gal_before:
		if bool(g.get("unlocked", false)):
			nat_gal_unlocked += 1
	var nat_rec_unlocked := 0
	for r in rec_before:
		if bool(r.get("unlocked", false)):
			nat_rec_unlocked += 1

	await _click_control(main.dialogue_hud.get_tool_button("settings"))
	if main.modal_stack.get_active_modal_name() != "settings":
		_fail("点击工具条[设置]未打开 SettingsModal")
		return
	await _click_control(main.modal_stack.get_unlock_all_checkbox())
	await _wait_frames(2)

	var gal_all: Array = core.call("get_gallery_catalog")
	var rec_all: Array = core.call("get_recollection_catalog")
	var all_gal_unlocked := 0
	for g in gal_all:
		if bool(g.get("unlocked", false)):
			all_gal_unlocked += 1
	var all_rec_unlocked := 0
	for r in rec_all:
		if bool(r.get("unlocked", false)):
			all_rec_unlocked += 1
	if gal_all.size() <= 0 or all_gal_unlocked != gal_all.size():
		_fail("开启一键全解锁后画廊未全部解锁: %d/%d" % [all_gal_unlocked, gal_all.size()])
		return
	if rec_all.size() != 26 or all_rec_unlocked != 26:
		_fail("开启一键全解锁后回想未全部解锁: %d/%d" % [all_rec_unlocked, rec_all.size()])
		return

	# 打开画廊并等待 12 槽缩略图异步就绪，截取 03_gallery_modal.png
	main.modal_stack.open_gallery(core)
	await _wait_frames(18)
	await _capture_png("03_gallery_modal.png")
	if _finished: return
	await _click_control(main.modal_stack.get_close_button())

	# 关窗后验证 12 槽画廊缩略图 texture 全部已解绑为 null
	for t in main.modal_stack._gallery_thumbs:
		if t.texture != null:
			_fail("关闭画廊后缩略图纹理未释放为 null")
			return

	# 再次打开设置页关闭 unlock_all_override -> 验证无损恢复自然解锁数
	await _click_control(main.dialogue_hud.get_tool_button("settings"))
	await _click_control(main.modal_stack.get_unlock_all_checkbox())
	await _wait_frames(2)
	var gal_after: Array = core.call("get_gallery_catalog")
	var rec_after: Array = core.call("get_recollection_catalog")
	var rest_gal := 0
	for g in gal_after:
		if bool(g.get("unlocked", false)):
			rest_gal += 1
	var rest_rec := 0
	for r in rec_after:
		if bool(r.get("unlocked", false)):
			rest_rec += 1
	if rest_gal != nat_gal_unlocked or rest_rec != nat_rec_unlocked:
		_fail("关闭一键全解锁后未能无损恢复自然解锁态: gal %d!=%d rec %d!=%d" % [rest_gal, nat_gal_unlocked, rest_rec, nat_rec_unlocked])
		return
	await _click_control(main.modal_stack.get_close_button())
	print("[PHASE3_VERIFY][OK] 3. 模态互斥防穿透 + 一键全解锁无损切换(gal=%d, rec=%d) + 03_gallery_modal.png" % [gal_all.size(), rec_all.size()])

	# ==========================================================================
	# 4. 真实脚本存读档 + 回滚恢复校验
	# ==========================================================================
	core.call("set_settings", {"text_speed": 100})
	var sp_snap: Dictionary = {}
	for _s in range(120):
		sp_snap = core.call("get_ui_snapshot")
		if bool(sp_snap.get("can_save", false)) and str(sp_snap.get("wait_state", "")) == "click" and int(sp_snap.get("rollback_depth", 0)) >= 2:
			break
		if str(sp_snap.get("wait_state", "")) == "click":
			await _click_pos(Vector2(640, 260))
		else:
			await _wait_frames(1)

	var saved_msg: int = int(sp_snap.get("msg_idx", -1))
	var saved_txt: String = str(sp_snap.get("text", ""))
	var saved_metrics: Dictionary = core.call("get_debug_metrics")
	var saved_stack_depth: int = int(saved_metrics.get("call_stack_depth", -1))
	var saved_obj_cnt: int = int(saved_metrics.get("active_obj_count", -1))
	var gen_before_save: int = int(core.call("get_session_gen"))
	if not bool(core.call("save_slot", 1)):
		_fail("save_slot(1) 失败")
		return

	# 推进至少 2 句
	var advanced_lines := 0
	var last_m := saved_msg
	for _adv in range(120):
		await _click_pos(Vector2(640, 260))
		await _wait_frames(2)
		var cur_s: Dictionary = core.call("get_ui_snapshot")
		var cm: int = int(cur_s.get("msg_idx", -1))
		if str(cur_s.get("wait_state", "")) == "click" and cm != last_m:
			advanced_lines += 1
			last_m = cm
			if advanced_lines >= 2:
				break
	if advanced_lines < 2:
		_fail("存档后未能推进 2 句对白")
		return

	# 测试回滚 rollback_step()
	var gen_before_rb: int = int(core.call("get_session_gen"))
	var msg_before_rb: int = int(core.call("get_ui_snapshot").get("msg_idx", -1))
	if not bool(core.call("rollback_step")):
		_fail("rollback_step() 返回 false")
		return
	main._after_restore_sync()
	await _wait_frames(2)
	if int(core.call("get_session_gen")) <= gen_before_rb:
		_fail("rollback_step 后 session_gen 未递增")
		return
	if int(core.call("get_ui_snapshot").get("msg_idx", -1)) == msg_before_rb:
		_fail("rollback_step 后 msg_idx 未回退")
		return

	# 测试读档 load_slot(1) 精确还原 saved_msg / saved_txt
	var gen_before_load: int = int(core.call("get_session_gen"))
	if not bool(core.call("load_slot", 1)):
		_fail("load_slot(1) 失败")
		return
	main._after_restore_sync()
	await _wait_frames(2)
	var restored_snap: Dictionary = core.call("get_ui_snapshot")
	if int(core.call("get_session_gen")) <= gen_before_load or int(core.call("get_session_gen")) <= gen_before_save:
		_fail("load_slot(1) 后 session_gen 未递增")
		return
	if int(restored_snap.get("msg_idx", -2)) != saved_msg or str(restored_snap.get("text", "")) != saved_txt:
		_fail("load_slot(1) 恢复不一致: got msg=%d vs saved=%d" % [int(restored_snap.get("msg_idx", -2)), saved_msg])
		return
	var restored_metrics: Dictionary = core.call("get_debug_metrics")
	if int(restored_metrics.get("call_stack_depth", -2)) != saved_stack_depth or int(restored_metrics.get("active_obj_count", -2)) != saved_obj_cnt:
		_fail("load_slot(1) 调用栈或舞台对象计数不一致: stack %d!=%d, obj %d!=%d" % [
			int(restored_metrics.get("call_stack_depth", -2)), saved_stack_depth,
			int(restored_metrics.get("active_obj_count", -2)), saved_obj_cnt
		])
		return
	print("[PHASE3_VERIFY][OK] 4. save_slot(1)->推进->rollback_step->load_slot(1) 100%% 精准还原 (msg=%d stack=%d obj=%d)" % [saved_msg, saved_stack_depth, saved_obj_cnt])

	# ==========================================================================
	# 5. 分支选项拦截与真实坐标点击推进（直跳含 SelEX 的真实脚本）
	# ==========================================================================
	core.call("set_debug_mode", true)
	var choice_hit := false
	for candidate_script in ["seen1000.sdt", "seen1500.sdt", "seen5000.sdt"]:
		if not bool(core.call("start_script_debug", candidate_script, "")):
			continue
		main._enter_playing_state()
		core.call("set_play_mode", "skip_all")
		for _t in range(900):
			var dflags: int = int(core.call("tick", 0.05))
			if dflags != 0:
				main.stage_renderer.sync_from_core(core, dflags)
			var cs: Dictionary = core.call("get_ui_snapshot")
			var ws: String = str(cs.get("wait_state", ""))
			if ws == "choice":
				choice_hit = true
				break
			if ws == "ended":
				break
		if choice_hit:
			break
	core.call("set_play_mode", "normal")
	core.call("set_debug_mode", false)
	main._refresh_playing_ui()
	await _wait_frames(3)

	if not choice_hit or not main.choice_modal.visible:
		_fail("未能抵达真实脚本分支选项 ChoiceModal")
		return

	# 选项期间点击底层舞台空白区 (80, 80)：必须被彻底拦截
	await _click_pos(Vector2(80, 80))
	if str(core.call("get_ui_snapshot").get("wait_state", "")) != "choice" or not main.choice_modal.visible:
		_fail("分支选项期间点击底层舞台发生穿透！")
		return

	# 真实坐标点击第 0 个选项按钮：必须提交并退出 choice 态
	var cbtn: Button = main.choice_modal.get_choice_button(0)
	if cbtn == null or not cbtn.visible:
		_fail("ChoiceModal 槽位 0 按钮不可见")
		return
	await _click_control(cbtn)
	await _wait_frames(4)
	if str(core.call("get_ui_snapshot").get("wait_state", "")) == "choice" or main.choice_modal.visible:
		_fail("点击分支选项按钮后未能退出 choice 态")
		return
	print("[PHASE3_VERIFY][OK] 5. 分支选项底层防穿透 + 真实坐标点击推进通过")

	# ==========================================================================
	# 6. 切后台暂停落盘 + 低内存警告 + 显存红线校验
	# ==========================================================================
	core.call("set_play_mode", "auto")
	main.notification(Node.NOTIFICATION_APPLICATION_PAUSED)
	await _wait_frames(2)
	if str(core.call("get_ui_snapshot").get("play_mode", "")) != "normal":
		_fail("NOTIFICATION_APPLICATION_PAUSED 后未自动切回 normal")
		return
	var global_json_path := VERIFY_SAVE_DIR + "/global.json"
	if not FileAccess.file_exists(global_json_path):
		_fail("NOTIFICATION_APPLICATION_PAUSED 未落盘 global.json: " + global_json_path)
		return

	var freed_bytes: int = int(core.call("notify_memory_warning"))
	var metrics: Dictionary = core.call("get_debug_metrics")
	var gpu_bytes: int = int(metrics.get("gpu_used_bytes", 0))
	var am2_bytes: int = int(metrics.get("am2_used_bytes", 0))
	if gpu_bytes > MAX_GPU_BYTES:
		_fail("GPU 静态纹理显存超 192MB 红线: %d" % gpu_bytes)
		return
	if am2_bytes > MAX_AM2_BYTES:
		_fail("AM2 动画池内存超 32MB 红线: %d" % am2_bytes)
		return
	if not _runtime_errors.is_empty():
		_fail("验收期间触发 runtime_error: " + str(_runtime_errors))
		return

	print("[PHASE3_VERIFY][PASS] ALL_6_CHECKS_OK gal=%d rec=%d freed=%d gpu_bytes=%d am2_bytes=%d session_gen=%d" % [
		gal_all.size(), rec_all.size(), freed_bytes, gpu_bytes, am2_bytes, int(metrics.get("session_gen", 0))
	])

	# 优雅释放防 RID 泄漏
	main.audio_pool.stop_all()
	main.stage_renderer.clear_stage()
	core.call("shutdown")
	main.free()
	_finished = true
	quit(0)
