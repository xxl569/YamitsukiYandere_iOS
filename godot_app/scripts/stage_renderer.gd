extends Control
class_name StageRenderer

## 固定 1280x720 逻辑舞台渲染器（无状态呈现终端，严守 No Double State 红线）。
##
## 核心红线：
## 1. 预建固定 128 个 Sprite2D 池动态映射到 1024 逻辑 OBJ 槽，零运行时 new()/queue_free()；
## 2. StageSubViewport 关闭 HDR2D 与透明背景，默认 UPDATE_DISABLED，仅脏位变更时触发 UPDATE_ONCE；
## 3. 过渡触发瞬间在应用新 OBJ 变更前冻结前帧到单张复用 ImageTexture，旧过渡未完触发新过渡先 Snap 清零再抓帧；
## 4. 固定 4 槽 AM2 TextureRect 绑定 core.get_am2_texture(slot)；
## 5. 监听 session_gen 变化时全池彻底清零，杜绝跨幕悬空残留。

const STAGE_WIDTH := 1280
const STAGE_HEIGHT := 720
const MAX_SPRITE_POOL := 128
const MAX_AM2_SLOTS := 4

const DIRTY_STAGE := 1 << 0
const DIRTY_AM2 := 1 << 1
const DIRTY_TRANSITION := 1 << 2
const DIRTY_SKIN_RELOAD := 1 << 6

@onready var stage_viewport_container: SubViewportContainer = $StageViewportContainer
@onready var stage_viewport: SubViewport = $StageViewportContainer/StageSubViewport
@onready var obj_pool_root: Node2D = $StageViewportContainer/StageSubViewport/ObjPool
@onready var am2_layer: Control = $StageViewportContainer/StageSubViewport/Am2Layer
@onready var transition_overlay: ColorRect = $TransitionOverlay
@onready var screen_fade_rect: ColorRect = $ScreenFadeRect

var _sprite_pool: Array[Sprite2D] = []
var _free_indices: Array[int] = []
var _pool_to_slot: Array[int] = []
var _slot_to_pool: Dictionary = {} # int(logic_slot) -> int(pool_idx)
var _slot_z_order: Dictionary = {} # int(logic_slot) -> int(z_order)
var _slot_am2_slot: Dictionary = {} # int(logic_slot) -> int(am2_slot)
var _pending_tex_slots: Dictionary = {} # int(logic_slot) -> true（等待同步配额下一帧补拉）

var _am2_rects: Array[TextureRect] = []
var _last_session_gen: int = -1

var _transition_active: bool = false
var _last_transition_kind: String = ""
var _last_transition_mask_hex: String = ""
var _last_transition_progress: float = 0.0
var _prev_frame_tex: ImageTexture = null
var _prev_frame_w: int = 0
var _prev_frame_h: int = 0
var _prev_frame_fmt: int = -1


func _ready() -> void:
	custom_minimum_size = Vector2(STAGE_WIDTH, STAGE_HEIGHT)
	clip_contents = true

	# 强制 iOS Metal 红线：关闭 HDR2D、关闭透明背景、平时禁刷新
	stage_viewport.size = Vector2i(STAGE_WIDTH, STAGE_HEIGHT)
	stage_viewport.disable_3d = true
	stage_viewport.transparent_bg = false
	stage_viewport.use_hdr_2d = false
	stage_viewport.render_target_update_mode = SubViewport.UPDATE_DISABLED

	# 预建固定 128 个 Sprite2D 视觉池（严禁运行时增删节点）
	_sprite_pool.resize(MAX_SPRITE_POOL)
	_pool_to_slot.resize(MAX_SPRITE_POOL)
	_free_indices.clear()
	for i in range(MAX_SPRITE_POOL):
		var spr := Sprite2D.new()
		spr.name = "ObjPoolSprite_%03d" % i
		spr.centered = false
		_reset_sprite(spr)
		obj_pool_root.add_child(spr)
		_sprite_pool[i] = spr
		_pool_to_slot[i] = -1
		_free_indices.push_back(MAX_SPRITE_POOL - 1 - i)

	# 绑定 4 个固定 AM2 TextureRect 槽位
	_am2_rects.clear()
	for i in range(MAX_AM2_SLOTS):
		var node_path := "Am2Slot%d" % i
		var rect: TextureRect = am2_layer.get_node_or_null(node_path)
		if rect == null:
			rect = TextureRect.new()
			rect.name = node_path
			rect.mouse_filter = Control.MOUSE_FILTER_IGNORE
			rect.expand_mode = TextureRect.EXPAND_IGNORE_SIZE
			rect.stretch_mode = TextureRect.STRETCH_KEEP_ASPECT_CENTERED
			rect.position = Vector2.ZERO
			rect.size = Vector2(STAGE_WIDTH, STAGE_HEIGHT)
			am2_layer.add_child(rect)
		rect.texture = null
		rect.visible = false
		_am2_rects.push_back(rect)

	transition_overlay.visible = false
	transition_overlay.mouse_filter = Control.MOUSE_FILTER_IGNORE
	screen_fade_rect.visible = false
	screen_fade_rect.color = Color(0.0, 0.0, 0.0, 0.0)
	screen_fade_rect.mouse_filter = Control.MOUSE_FILTER_IGNORE


## 根据 tick() 返回的 DirtyFlags 同步舞台、AM2 动画与过渡特效。
func sync_from_core(core: Object, dirty_flags: int) -> void:
	if core == null:
		return

	var cur_gen: int = int(core.call("get_session_gen"))
	if _last_session_gen != cur_gen:
		clear_stage()
		_last_session_gen = cur_gen

	var need_viewport_redraw := false

	# 1. 拉取并应用舞台 OBJ 与过渡增量
	if (dirty_flags & (DIRTY_STAGE | DIRTY_TRANSITION | DIRTY_SKIN_RELOAD)) != 0:
		var batch: Dictionary = core.call("take_stage_deltas")
		if batch.get("ok", false):
			var batch_gen: int = int(batch.get("session_gen", cur_gen))
			if batch_gen != _last_session_gen:
				clear_stage()
				_last_session_gen = batch_gen

			var tr: Dictionary = batch.get("transition", {})
			var tr_active: bool = bool(tr.get("active", false))
			var tr_kind: String = str(tr.get("kind", "cross_fade"))
			var tr_mask_hex: String = str(tr.get("mask_raw_hex", ""))
			var tr_progress: float = clampf(float(tr.get("progress", 0.0)), 0.0, 1.0)

			# 过渡触发前瞬间冻结旧画面（防重入：旧过渡未完先 Snap 清零再抓帧）
			var is_new_transition := tr_active and (
				(not _transition_active)
				or tr_kind != _last_transition_kind
				or tr_mask_hex != _last_transition_mask_hex
				or (tr_progress + 0.001 < _last_transition_progress)
			)
			if is_new_transition:
				if _transition_active:
					_snap_clear_transition()
				_freeze_prev_frame()
				_begin_transition(core, tr_kind, tr_mask_hex, tr_progress)
			elif tr_active:
				_update_transition_progress(tr_progress)
			elif _transition_active:
				_snap_clear_transition()

			# 应用本批脏 OBJ 增量（在冻结前帧之后写入新画面）
			var objects: Array = batch.get("objects", [])
			if not objects.is_empty():
				_apply_obj_deltas(core, objects)
				need_viewport_redraw = true

			# 同步全屏淡入淡出与震动偏移
			var fade_active: bool = bool(tr.get("fade_active", false))
			var fade_alpha: float = clampf(float(tr.get("fade_alpha", 0.0)), 0.0, 1.0)
			var fade_color: Color = tr.get("fade_color", Color(0.0, 0.0, 0.0, 0.0))
			if fade_active and fade_alpha > 0.001:
				screen_fade_rect.color = Color(fade_color.r, fade_color.g, fade_color.b, fade_alpha)
				screen_fade_rect.visible = true
			else:
				screen_fade_rect.visible = false
				screen_fade_rect.color = Color(0.0, 0.0, 0.0, 0.0)

			var shake_dx: int = int(tr.get("screen_shake_dx", 0))
			var shake_dy: int = int(tr.get("screen_shake_dy", 0))
			stage_viewport_container.position = Vector2(float(shake_dx), float(shake_dy))

	# 2. 补拉因同步配额延迟而尚未绑定纹理的活跃逻辑槽
	if not _pending_tex_slots.is_empty():
		var retry_slots: Array = _pending_tex_slots.keys()
		for logic_slot in retry_slots:
			if not _slot_to_pool.has(logic_slot):
				_pending_tex_slots.erase(logic_slot)
				continue
			var tex: Texture2D = core.call("get_obj_texture", int(logic_slot))
			if tex != null:
				var pool_idx: int = int(_slot_to_pool[logic_slot])
				_sprite_pool[pool_idx].texture = tex
				_pending_tex_slots.erase(logic_slot)
				need_viewport_redraw = true

	# 3. 同步固定 4 槽 AM2 纹理（原地 ImageTexture.update()，零节点重建）
	if (dirty_flags & DIRTY_AM2) != 0:
		if _sync_am2_slots(core):
			need_viewport_redraw = true

	# 4. 仅在有真实视觉变更时单帧触发 StageSubViewport 重绘
	if need_viewport_redraw:
		request_viewport_redraw()


## 主动触发一次 StageSubViewport 单帧刷新（刷完自动回到空闲）。
func request_viewport_redraw() -> void:
	if stage_viewport != null:
		stage_viewport.render_target_update_mode = SubViewport.UPDATE_ONCE


## 清空全部 128 视觉池、4 个 AM2 槽、过渡与震动瞬态（session_gen 变化或回标题时调用）。
func clear_stage() -> void:
	var active_slots: Array = _slot_to_pool.keys()
	for s in active_slots:
		_release_logic_slot(int(s))
	_slot_to_pool.clear()
	_slot_z_order.clear()
	_slot_am2_slot.clear()
	_pending_tex_slots.clear()

	for rect in _am2_rects:
		rect.texture = null
		rect.visible = false

	_snap_clear_transition()
	screen_fade_rect.visible = false
	screen_fade_rect.color = Color(0.0, 0.0, 0.0, 0.0)
	stage_viewport_container.position = Vector2.ZERO
	request_viewport_redraw()


## 返回当前已分配的视觉池活跃槽位计数（用于调试与自动化验收）。
func get_active_pool_count() -> int:
	return _slot_to_pool.size()


## 返回固定预建池总容量（恒为 128）。
func get_pool_capacity() -> int:
	return _sprite_pool.size()


func _apply_obj_deltas(core: Object, objects: Array) -> void:
	var z_order_dirty := false
	for item in objects:
		var od: Dictionary = item
		var slot_id: int = int(od.get("slot", -1))
		if slot_id < 0:
			continue

		var loaded: bool = bool(od.get("loaded", false))
		var vis: bool = bool(od.get("visible", false))
		if not loaded and not vis:
			if _slot_to_pool.has(slot_id):
				_release_logic_slot(slot_id)
				z_order_dirty = true
			continue

		var pool_idx := _acquire_logic_slot(slot_id)
		if pool_idx < 0:
			continue

		var spr: Sprite2D = _sprite_pool[pool_idx]
		var px: float = float(int(od.get("x", 0)) + int(od.get("offset_x", 0)) + int(od.get("shake_dx", 0)))
		var py: float = float(int(od.get("y", 0)) + int(od.get("offset_y", 0)) + int(od.get("shake_dy", 0)))
		spr.position = Vector2(px, py)
		spr.scale = Vector2.ONE
		spr.rotation = 0.0

		var col: Color = od.get("color", Color.WHITE)
		var alpha_norm: float = clampf(float(int(od.get("alpha", 255))) / 255.0, 0.0, 1.0)
		spr.modulate = Color(col.r, col.g, col.b, alpha_norm * col.a)

		var dst_w: int = int(od.get("width", 0))
		var dst_h: int = int(od.get("height", 0))
		var src_x: int = int(od.get("src_x", 0))
		var src_y: int = int(od.get("src_y", 0))
		var src_w: int = int(od.get("src_w", 0))
		var src_h: int = int(od.get("src_h", 0))
		if src_w > 0 and src_h > 0:
			spr.region_enabled = true
			spr.region_rect = Rect2(float(src_x), float(src_y), float(src_w), float(src_h))
			if dst_w > 0 and dst_h > 0:
				spr.scale = Vector2(float(dst_w) / float(src_w), float(dst_h) / float(src_h))
			else:
				spr.scale = Vector2.ONE
		else:
			spr.region_enabled = false
			spr.region_rect = Rect2()
			spr.scale = Vector2.ONE

		var is_am2: bool = bool(od.get("is_am2", false))
		var am2_slot: int = int(od.get("am2_slot", -1))
		if is_am2 and am2_slot >= 0 and am2_slot < MAX_AM2_SLOTS:
			_slot_am2_slot[slot_id] = am2_slot
			_pending_tex_slots.erase(slot_id)
			var am2_tex: Texture2D = core.call("get_am2_texture", am2_slot)
			if am2_tex != null:
				spr.texture = am2_tex
		else:
			_slot_am2_slot.erase(slot_id)
			var asset_hex: String = str(od.get("asset_raw_hex", ""))
			if not asset_hex.is_empty():
				var tex: Texture2D = core.call("get_obj_texture", slot_id)
				if tex != null:
					spr.texture = tex
					_pending_tex_slots.erase(slot_id)
				else:
					_pending_tex_slots[slot_id] = true
			else:
				spr.texture = null
				_pending_tex_slots.erase(slot_id)

		# 若无裁剪但指定了目标缩放尺寸且与纹理原始尺寸不同，按比例缩放
		if (not spr.region_enabled) and spr.texture != null and dst_w > 0 and dst_h > 0:
			var tsz := spr.texture.get_size()
			if tsz.x > 0.0 and tsz.y > 0.0 and (int(tsz.x) != dst_w or int(tsz.y) != dst_h):
				spr.scale = Vector2(float(dst_w) / tsz.x, float(dst_h) / tsz.y)

		var z_ord: int = int(od.get("z_order", slot_id))
		if not _slot_z_order.has(slot_id) or int(_slot_z_order[slot_id]) != z_ord:
			_slot_z_order[slot_id] = z_ord
			z_order_dirty = true

		spr.visible = vis

	if z_order_dirty:
		_refresh_z_indices()


func _sync_am2_slots(core: Object) -> bool:
	var changed := false
	# 先记录哪些 am2_slot 已被舞台 OBJ 绑定（避免独立 Am2Layer 与 ObjPool 重复叠画）
	var bound_am2_slots: Dictionary = {}
	for logic_slot in _slot_am2_slot.keys():
		var am2_idx: int = int(_slot_am2_slot[logic_slot])
		bound_am2_slots[am2_idx] = true
		if _slot_to_pool.has(logic_slot):
			var tex_obj: Texture2D = core.call("get_am2_texture", am2_idx)
			var pool_idx: int = int(_slot_to_pool[logic_slot])
			if tex_obj != null:
				_sprite_pool[pool_idx].texture = tex_obj
				changed = true

	# 同步 4 个固定 AM2 槽位（例如标题直驱的 TitleBG.am2 挂于槽 0）
	for i in range(MAX_AM2_SLOTS):
		var rect: TextureRect = _am2_rects[i]
		if bound_am2_slots.has(i):
			if rect.visible or rect.texture != null:
				rect.texture = null
				rect.visible = false
				changed = true
			continue
		var tex: Texture2D = core.call("get_am2_texture", i)
		if tex != null:
			rect.texture = tex
			rect.visible = true
			changed = true
		elif rect.visible or rect.texture != null:
			rect.texture = null
			rect.visible = false
			changed = true
	return changed


func _acquire_logic_slot(slot_id: int) -> int:
	if _slot_to_pool.has(slot_id):
		return int(_slot_to_pool[slot_id])
	if _free_indices.is_empty():
		push_error("StageRenderer: 活跃 OBJ 槽位超过 %d 上限，截断逻辑槽 %d" % [MAX_SPRITE_POOL, slot_id])
		return -1
	var pool_idx: int = int(_free_indices.pop_back())
	_reset_sprite(_sprite_pool[pool_idx])
	_slot_to_pool[slot_id] = pool_idx
	_pool_to_slot[pool_idx] = slot_id
	return pool_idx


func _release_logic_slot(slot_id: int) -> void:
	if not _slot_to_pool.has(slot_id):
		return
	var pool_idx: int = int(_slot_to_pool[slot_id])
	_slot_to_pool.erase(slot_id)
	_slot_z_order.erase(slot_id)
	_slot_am2_slot.erase(slot_id)
	_pending_tex_slots.erase(slot_id)
	_pool_to_slot[pool_idx] = -1
	_reset_sprite(_sprite_pool[pool_idx])
	_free_indices.push_back(pool_idx)


func _reset_sprite(spr: Sprite2D) -> void:
	spr.position = Vector2.ZERO
	spr.scale = Vector2.ONE
	spr.rotation = 0.0
	spr.modulate = Color.WHITE
	spr.self_modulate = Color.WHITE
	spr.region_enabled = false
	spr.region_rect = Rect2()
	spr.texture = null
	spr.z_index = 0
	spr.material = null
	spr.visible = false


## 严格按 (z_order, logic_slot) 全序为全部活跃槽位重算 z_index（确保 0..127 绝不越界）。
func _refresh_z_indices() -> void:
	var slots: Array = _slot_to_pool.keys()
	if slots.is_empty():
		return
	slots.sort_custom(func(a: int, b: int) -> bool:
		var za: int = int(_slot_z_order.get(a, a))
		var zb: int = int(_slot_z_order.get(b, b))
		if za != zb:
			return za < zb
		return a < b
	)
	for rank in range(slots.size()):
		var logic_slot: int = int(slots[rank])
		var pool_idx: int = int(_slot_to_pool[logic_slot])
		_sprite_pool[pool_idx].z_index = rank


func _freeze_prev_frame() -> void:
	if stage_viewport == null:
		return
	var vp_tex := stage_viewport.get_texture()
	if vp_tex == null:
		return
	var img: Image = vp_tex.get_image()
	if img == null or img.is_empty():
		return

	var w := img.get_width()
	var h := img.get_height()
	var fmt := img.get_format()
	if _prev_frame_tex != null and _prev_frame_w == w and _prev_frame_h == h and _prev_frame_fmt == fmt:
		_prev_frame_tex.update(img)
	else:
		_prev_frame_tex = ImageTexture.create_from_image(img)
		_prev_frame_w = w
		_prev_frame_h = h
		_prev_frame_fmt = fmt


func _begin_transition(core: Object, kind: String, mask_hex: String, progress: float) -> void:
	var mat := transition_overlay.material as ShaderMaterial
	if mat == null:
		return

	var mode := 0
	if kind == "mask_wipe" and not mask_hex.is_empty():
		var mask_tex: Texture2D = core.call("get_mask_texture", mask_hex)
		if mask_tex != null:
			mat.set_shader_parameter("mask_tex", mask_tex)
			mode = 1
	elif kind == "zoom_fade":
		mode = 2

	if _prev_frame_tex != null:
		mat.set_shader_parameter("prev_frame", _prev_frame_tex)
	mat.set_shader_parameter("mode", mode)
	mat.set_shader_parameter("feather", 0.08)
	mat.set_shader_parameter("progress", progress)

	_transition_active = true
	_last_transition_kind = kind
	_last_transition_mask_hex = mask_hex
	_last_transition_progress = progress
	transition_overlay.visible = _prev_frame_tex != null


func _update_transition_progress(progress: float) -> void:
	var mat := transition_overlay.material as ShaderMaterial
	if mat != null:
		mat.set_shader_parameter("progress", progress)
	_last_transition_progress = progress


func _snap_clear_transition() -> void:
	_transition_active = false
	_last_transition_kind = ""
	_last_transition_mask_hex = ""
	_last_transition_progress = 0.0
	transition_overlay.visible = false
	var mat := transition_overlay.material as ShaderMaterial
	if mat != null:
		mat.set_shader_parameter("progress", 1.0)
