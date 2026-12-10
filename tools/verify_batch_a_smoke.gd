extends SceneTree

## Phase 3 Batch A 无头烟雾验真脚本（带内置 25s 兜底超时与显式 quit(1) 退出）。

const RAW_GAME_DIR := "U:/anti/yz/raw_games/病みつきヤンデレハーレム！(DL版)"
const SMOKE_SAVE_DIR := "U:/anti/yz/projects/YamitsukiYandere_iOS/tools/_smoke_saves_batch_a"

var _elapsed: float = 0.0
var _done: bool = false
var _runtime_errors: Array[String] = []


func _fail(reason: String) -> void:
	printerr("[BATCH_A_SMOKE][FAIL] " + reason)
	_done = true
	quit(1)


func _initialize() -> void:
	# 延迟到首帧 _process 执行，保证 SceneTree 与 GDExtension 完全就绪
	pass


func _process(delta: float) -> bool:
	_elapsed += delta
	if _elapsed > 25.0 and not _done:
		printerr("[BATCH_A_SMOKE][TIMEOUT] 内部兜底 25s 超时触发")
		quit(124)
		return true

	if _done:
		return true

	_done = true
	_run_smoke()
	return true


func _run_smoke() -> void:
	# 1. 校验 YamitsukiCore 扩展类已注册
	if not ClassDB.class_exists("YamitsukiCore"):
		_fail("ClassDB 中未找到 YamitsukiCore，GDExtension 未成功加载")
		return

	var core: Node = ClassDB.instantiate("YamitsukiCore")
	if core == null:
		_fail("实例化 YamitsukiCore 失败")
		return
	core.name = "YamitsukiCoreSmoke"
	core.connect("runtime_error", func(msg: String) -> void:
		_runtime_errors.push_back(msg)
	)
	root.add_child(core)

	# 2. 挂载原版只读游戏目录（独立临时存档目录）
	DirAccess.make_dir_recursive_absolute(SMOKE_SAVE_DIR)
	var mount_res: Dictionary = core.call("mount_game_dir_with_save", RAW_GAME_DIR, SMOKE_SAVE_DIR)
	if not bool(mount_res.get("ok", false)):
		_fail("mount_game_dir_with_save 失败: %s" % str(mount_res))
		return
	var cg_count: int = int(mount_res.get("cg_count", 0))
	var anim_count: int = int(mount_res.get("anim_count", 0))
	var mask_count: int = int(mount_res.get("mask_count", 0))
	if cg_count != 1320 or anim_count != 17 or mask_count != 49:
		_fail("封包计数异常: cg=%d anim=%d mask=%d" % [cg_count, anim_count, mask_count])
		return

	# 3. 启动 TitleBG.am2 并推进 10 帧拿到有效 ImageTexture
	if not bool(core.call("start_title_am2", "TitleBG.am2")):
		_fail("start_title_am2(TitleBG.am2) 返回 false")
		return

	var am2_tex: Texture2D = null
	var am2_dirty_hits := 0
	for _i in range(10):
		var dirty: int = int(core.call("tick", 0.05))
		if (dirty & (1 << 1)) != 0:
			am2_dirty_hits += 1
		var t: Texture2D = core.call("get_am2_texture", 0)
		if t != null:
			am2_tex = t

	if am2_tex == null or not (am2_tex is ImageTexture):
		_fail("TitleBG.am2 推进 10 帧后未拿到有效 ImageTexture")
		return
	if am2_tex.get_width() != 1280 or am2_tex.get_height() != 720:
		_fail("TitleBG.am2 纹理尺寸异常: %dx%d" % [am2_tex.get_width(), am2_tex.get_height()])
		return

	# 4. 校验 5 项桥接微补 FFI 契约
	var gallery: Array = core.call("get_gallery_catalog")
	if gallery.is_empty():
		_fail("get_gallery_catalog 返回空")
		return
	var first_items: Array = gallery[0].get("items", [])
	if first_items.is_empty():
		_fail("画廊首组 items 为空")
		return
	var sample_hex: String = str(first_items[0].get("asset_file_hex", ""))
	var gal_tex: Texture2D = core.call("get_asset_texture", sample_hex, 0)
	if gal_tex == null or not (gal_tex is ImageTexture) or gal_tex.get_width() <= 0:
		_fail("get_asset_texture 未返回有效 ImageTexture (hex=%s)" % sample_hex)
		return

	var ui_snap: Dictionary = core.call("get_ui_snapshot")
	if not ui_snap.has("visible_chars") or not ui_snap.has("total_chars"):
		_fail("UiSnapshot 缺少 visible_chars 或 total_chars 字段")
		return

	core.call("set_debug_mode", false)
	if bool(core.call("start_script_debug", "seen1000.sdt", "")):
		_fail("debug_mode=false 时 start_script_debug 必须拒绝返回 false")
		return

	var metrics: Dictionary = core.call("get_debug_metrics")
	for req_key in ["script_raw", "opcode_idx", "call_stack_depth", "active_obj_count", "gpu_used_bytes", "am2_used_bytes", "session_gen"]:
		if not metrics.has(req_key):
			_fail("get_debug_metrics 缺少字段: %s" % req_key)
			return
	if int(metrics.get("gpu_used_bytes", 0)) <= 0 or int(metrics.get("am2_used_bytes", 0)) <= 0:
		_fail("get_debug_metrics 显存统计异常: %s" % str(metrics))
		return

	if not bool(core.call("flush_global_save")):
		_fail("flush_global_save 返回 false")
		return
	if bool(core.call("notify_audio_finished", 1002, 999999)):
		_fail("过期音频令牌 notify_audio_finished 必须返回 false")
		return

	# 5. 加载并验真 StageViewport.tscn（128 视觉池 + SubViewport 约束 + AM2 绑定）
	var stage_packed: PackedScene = load("res://scenes/StageViewport.tscn")
	if stage_packed == null:
		_fail("加载 res://scenes/StageViewport.tscn 失败")
		return
	var stage: Node = stage_packed.instantiate()
	if stage == null:
		_fail("实例化 StageViewport.tscn 失败")
		return
	root.add_child(stage)

	var pool_cap: int = int(stage.call("get_pool_capacity"))
	if pool_cap != 128:
		_fail("StageRenderer 固定视觉池容量异常: %d != 128" % pool_cap)
		return
	var sub_vp: SubViewport = stage.get_node("StageViewportContainer/StageSubViewport")
	if sub_vp.use_hdr_2d or sub_vp.transparent_bg or sub_vp.render_target_update_mode != SubViewport.UPDATE_DISABLED:
		_fail("StageSubViewport 配置违反 Metal 红线: hdr=%s trans=%s mode=%d" % [str(sub_vp.use_hdr_2d), str(sub_vp.transparent_bg), int(sub_vp.render_target_update_mode)])
		return

	stage.call("sync_from_core", core, (1 << 1))
	var am2_rect: TextureRect = stage.get_node("StageViewportContainer/StageSubViewport/Am2Layer/Am2Slot0")
	if am2_rect.texture == null or not am2_rect.visible:
		_fail("StageRenderer.sync_from_core 未正确绑定 Am2Slot0 纹理")
		return

	# 6. 加载并验真 audio_pool.gd（1 BGM + 1 Voice + 8 SE 固定池）
	var audio_script: GDScript = load("res://scripts/audio_pool.gd")
	if audio_script == null:
		_fail("加载 res://scripts/audio_pool.gd 失败")
		return
	var audio_pool: Node = audio_script.new()
	if audio_pool == null:
		_fail("实例化 AudioPool 失败")
		return
	root.add_child(audio_pool)
	if audio_pool.get_child_count() != 10:
		_fail("AudioPool 固定节点数异常: %d != 10 (1 BGM + 1 Voice + 8 SE)" % audio_pool.get_child_count())
		return
	audio_pool.call("apply_ops", core)

	if not _runtime_errors.is_empty():
		_fail("运行期间触发 runtime_error: %s" % str(_runtime_errors))
		return

	print("[BATCH_A_SMOKE][PASS] YamitsukiCore=OK cg=%d anim=%d mask=%d TitleBG=%dx%d am2_dirty=%d gal_tex=%dx%d pool=%d audio_nodes=%d gpu_bytes=%d am2_bytes=%d" % [
		cg_count, anim_count, mask_count,
		am2_tex.get_width(), am2_tex.get_height(), am2_dirty_hits,
		gal_tex.get_width(), gal_tex.get_height(),
		pool_cap, audio_pool.get_child_count(),
		int(metrics.get("gpu_used_bytes", 0)),
		int(metrics.get("am2_used_bytes", 0)),
	])

	# 7. 优雅释放（零 RID 泄漏）
	audio_pool.call("stop_all")
	stage.call("clear_stage")
	core.call("shutdown")
	audio_pool.free()
	stage.free()
	core.free()
	quit(0)
