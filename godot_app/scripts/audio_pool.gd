extends Node
class_name AudioPool

## 固定 1 BGM + 1 Voice + 8 SE AudioStreamPlayer 池（零运行时节点增删）。
##
## 关键机制：
## 1. 解析 core.take_audio_ops() + core.take_audio_bytes()（AudioStreamOggVorbis.load_from_buffer）；
## 2. 逐通道追踪单调递增 play_token，finished 信号严格回传 core.notify_audio_finished(channel, token)；
## 3. 高频短 SE 采用小容量 LRU 复用解码流；单首 Voice 播放完立即释放流内存；
## 4. 支持主/BGM/Voice/SE 音量控制与 fade_in_ms / fade_out_ms 平滑淡入淡出。

const AUDIO_CH_BGM := 1001
const AUDIO_CH_VOICE := 1002
const SE_POOL_SIZE := 8
const SE_LRU_CAPACITY := 16
const SILENT_DB := -80.0

var _core: Object = null
var _last_session_gen: int = -1

var _bgm_player: AudioStreamPlayer = null
var _voice_player: AudioStreamPlayer = null
var _se_players: Array[AudioStreamPlayer] = []

var _bgm_token: int = 0
var _bgm_looped: bool = true
var _bgm_fade_tween: Tween = null

var _voice_token: int = 0

var _se_logic_channels: Array[int] = []
var _se_tokens: Array[int] = []
var _se_looped: Array[bool] = []
var _se_use_seq: Array[int] = []
var _se_fade_tweens: Array[Tween] = []
var _next_use_seq: int = 1

var _master_vol: float = 1.0
var _bgm_vol: float = 1.0
var _voice_vol: float = 1.0
var _se_vol_by_ch: Dictionary = {} # int(logic_ch) -> float(0..1)

# 高频短 SE 小容量 LRU：hex -> AudioStreamOggVorbis，顺序数组维护最近使用次序
var _se_stream_cache: Dictionary = {}
var _se_lru_order: Array[String] = []


func _ready() -> void:
	_bgm_player = AudioStreamPlayer.new()
	_bgm_player.name = "BgmPlayer"
	_bgm_player.finished.connect(_on_bgm_finished)
	add_child(_bgm_player)

	_voice_player = AudioStreamPlayer.new()
	_voice_player.name = "VoicePlayer"
	_voice_player.finished.connect(_on_voice_finished)
	add_child(_voice_player)

	_se_players.resize(SE_POOL_SIZE)
	_se_logic_channels.resize(SE_POOL_SIZE)
	_se_tokens.resize(SE_POOL_SIZE)
	_se_looped.resize(SE_POOL_SIZE)
	_se_use_seq.resize(SE_POOL_SIZE)
	_se_fade_tweens.resize(SE_POOL_SIZE)
	for i in range(SE_POOL_SIZE):
		var p := AudioStreamPlayer.new()
		p.name = "SePlayer_%d" % i
		p.finished.connect(_on_se_finished.bind(i))
		add_child(p)
		_se_players[i] = p
		_se_logic_channels[i] = -1
		_se_tokens[i] = 0
		_se_looped[i] = false
		_se_use_seq[i] = 0
		_se_fade_tweens[i] = null


## 消费核心本帧产生的全部音频增量操作。
func apply_ops(core: Object) -> void:
	if core == null:
		return
	_core = core

	var cur_gen: int = int(core.call("get_session_gen"))
	if _last_session_gen != -1 and _last_session_gen != cur_gen:
		stop_all()
	_last_session_gen = cur_gen

	var ops: Array = core.call("take_audio_ops")
	for item in ops:
		var op_dict: Dictionary = item
		var kind: String = str(op_dict.get("op", ""))
		match kind:
			"play_bgm":
				_handle_play_bgm(core, op_dict)
			"stop_bgm":
				_handle_stop_bgm(int(op_dict.get("fade_out_ms", 0)))
			"set_bgm_volume":
				_bgm_vol = clampf(float(int(op_dict.get("volume", 100))) / 100.0, 0.0, 1.0)
				_kill_tween(_bgm_fade_tween)
				_bgm_fade_tween = null
				_bgm_player.volume_db = _linear_to_db_safe(_master_vol * _bgm_vol)
			"play_voice":
				_handle_play_voice(core, op_dict)
			"stop_voice":
				_handle_stop_voice()
			"set_voice_volume":
				_voice_vol = clampf(float(int(op_dict.get("volume", 100))) / 100.0, 0.0, 1.0)
				_voice_player.volume_db = _linear_to_db_safe(_master_vol * _voice_vol)
			"play_se":
				_handle_play_se(core, op_dict)
			"stop_se":
				_handle_stop_se(int(op_dict.get("channel", -1)), int(op_dict.get("fade_out_ms", 0)))
			"set_se_volume":
				var ch: int = int(op_dict.get("channel", -1))
				var vol: float = clampf(float(int(op_dict.get("volume", 100))) / 100.0, 0.0, 1.0)
				_se_vol_by_ch[ch] = vol
				var idx := _find_se_pool_by_channel(ch)
				if idx >= 0:
					_kill_tween(_se_fade_tweens[idx])
					_se_fade_tweens[idx] = null
					_se_players[idx].volume_db = _linear_to_db_safe(_master_vol * vol)
			"set_master_volume":
				_master_vol = clampf(float(int(op_dict.get("volume", 100))) / 100.0, 0.0, 1.0)
				_refresh_all_volumes()
			"stop_all":
				stop_all()


## 停止全部通道并清空令牌与临时 Voice 流。
func stop_all() -> void:
	_kill_tween(_bgm_fade_tween)
	_bgm_fade_tween = null
	_bgm_token = 0
	if _bgm_player != null:
		_bgm_player.stop()
		_bgm_player.stream = null

	_voice_token = 0
	if _voice_player != null:
		_voice_player.stop()
		_voice_player.stream = null

	for i in range(_se_players.size()):
		_kill_tween(_se_fade_tweens[i])
		_se_fade_tweens[i] = null
		_se_logic_channels[i] = -1
		_se_tokens[i] = 0
		_se_looped[i] = false
		_se_players[i].stop()
		_se_players[i].stream = null


## 清空 SE 流 LRU 缓存（供低内存回调调用）。
func clear_se_cache() -> void:
	_se_stream_cache.clear()
	_se_lru_order.clear()


## BGM 鉴赏室试听接口（复用 BGM 固定播放器，不影响 VM 剧情状态）。
func play_preview_bgm(core: Object, asset_raw_hex: String) -> bool:
	if core == null or asset_raw_hex.is_empty():
		return false
	var bytes: PackedByteArray = core.call("take_audio_bytes", asset_raw_hex)
	if bytes.is_empty():
		return false
	var stream := AudioStreamOggVorbis.load_from_buffer(bytes)
	if stream == null:
		push_error("AudioPool: 解码试听 BGM Ogg 失败 (%s)" % asset_raw_hex)
		return false
	stream.loop = true
	_bgm_token = 0
	_bgm_looped = true
	_kill_tween(_bgm_fade_tween)
	_bgm_fade_tween = null
	_bgm_player.stop()
	_bgm_player.stream = stream
	_bgm_player.volume_db = _linear_to_db_safe(_master_vol * _bgm_vol)
	_bgm_player.play()
	return true


## 停止 BGM 鉴赏室试听。
func stop_preview_bgm() -> void:
	_handle_stop_bgm(0)


func _handle_play_bgm(core: Object, op: Dictionary) -> void:
	var hex: String = str(op.get("asset_raw_hex", ""))
	if hex.is_empty():
		return
	var bytes: PackedByteArray = core.call("take_audio_bytes", hex)
	if bytes.is_empty():
		return
	var stream := AudioStreamOggVorbis.load_from_buffer(bytes)
	if stream == null:
		push_error("AudioPool: 解码 BGM Ogg 失败 (%s)" % hex)
		return

	var looped: bool = bool(op.get("looped", true))
	var vol: float = clampf(float(int(op.get("volume", 100))) / 100.0, 0.0, 1.0)
	var fade_in_ms: int = maxi(0, int(op.get("fade_in_ms", 0)))
	var token: int = int(op.get("play_token", 0))

	stream.loop = looped
	_bgm_vol = vol
	_bgm_looped = looped
	_bgm_token = token
	_kill_tween(_bgm_fade_tween)
	_bgm_fade_tween = null

	var target_db := _linear_to_db_safe(_master_vol * _bgm_vol)
	_bgm_player.stop()
	_bgm_player.stream = stream
	if fade_in_ms > 0:
		_bgm_player.volume_db = SILENT_DB
		_bgm_player.play()
		_bgm_fade_tween = create_tween()
		_bgm_fade_tween.tween_property(_bgm_player, "volume_db", target_db, float(fade_in_ms) / 1000.0)
	else:
		_bgm_player.volume_db = target_db
		_bgm_player.play()


func _handle_stop_bgm(fade_out_ms: int) -> void:
	_bgm_token = 0
	_kill_tween(_bgm_fade_tween)
	_bgm_fade_tween = null
	if not _bgm_player.playing:
		_bgm_player.stream = null
		return
	if fade_out_ms > 0:
		_bgm_fade_tween = create_tween()
		_bgm_fade_tween.tween_property(_bgm_player, "volume_db", SILENT_DB, float(fade_out_ms) / 1000.0)
		_bgm_fade_tween.tween_callback(func() -> void:
			_bgm_player.stop()
			_bgm_player.stream = null
		)
	else:
		_bgm_player.stop()
		_bgm_player.stream = null


func _handle_play_voice(core: Object, op: Dictionary) -> void:
	var hex: String = str(op.get("asset_raw_hex", ""))
	if hex.is_empty():
		return
	var bytes: PackedByteArray = core.call("take_audio_bytes", hex)
	if bytes.is_empty():
		return
	var stream := AudioStreamOggVorbis.load_from_buffer(bytes)
	if stream == null:
		push_error("AudioPool: 解码 Voice Ogg 失败 (%s)" % hex)
		return

	stream.loop = false
	_voice_vol = clampf(float(int(op.get("volume", 100))) / 100.0, 0.0, 1.0)
	_voice_token = int(op.get("play_token", 0))
	_voice_player.stop()
	_voice_player.stream = stream
	_voice_player.volume_db = _linear_to_db_safe(_master_vol * _voice_vol)
	_voice_player.play()


func _handle_stop_voice() -> void:
	_voice_token = 0
	_voice_player.stop()
	_voice_player.stream = null


func _handle_play_se(core: Object, op: Dictionary) -> void:
	var ch: int = int(op.get("channel", 0))
	var hex: String = str(op.get("asset_raw_hex", ""))
	if hex.is_empty():
		return
	var looped: bool = bool(op.get("looped", false))
	var vol: float = clampf(float(int(op.get("volume", 100))) / 100.0, 0.0, 1.0)
	var fade_in_ms: int = maxi(0, int(op.get("fade_in_ms", 0)))
	var token: int = int(op.get("play_token", 0))

	var stream := _load_se_stream_cached(core, hex)
	if stream == null:
		return
	# 复制轻引用并单独设置 loop，避免同资源不同通道相互篡改循环标记
	var play_stream: AudioStreamOggVorbis = stream.duplicate() as AudioStreamOggVorbis
	if play_stream == null:
		play_stream = stream
	play_stream.loop = looped

	var pool_idx := _allocate_se_pool_slot(ch)
	_se_vol_by_ch[ch] = vol
	_se_logic_channels[pool_idx] = ch
	_se_tokens[pool_idx] = token
	_se_looped[pool_idx] = looped
	_se_use_seq[pool_idx] = _next_use_seq
	_next_use_seq += 1

	_kill_tween(_se_fade_tweens[pool_idx])
	_se_fade_tweens[pool_idx] = null

	var p := _se_players[pool_idx]
	var target_db := _linear_to_db_safe(_master_vol * vol)
	p.stop()
	p.stream = play_stream
	if fade_in_ms > 0:
		p.volume_db = SILENT_DB
		p.play()
		var tw := create_tween()
		tw.tween_property(p, "volume_db", target_db, float(fade_in_ms) / 1000.0)
		_se_fade_tweens[pool_idx] = tw
	else:
		p.volume_db = target_db
		p.play()


func _handle_stop_se(ch: int, fade_out_ms: int) -> void:
	var idx := _find_se_pool_by_channel(ch)
	if idx < 0:
		return
	_se_tokens[idx] = 0
	_se_looped[idx] = false
	_kill_tween(_se_fade_tweens[idx])
	_se_fade_tweens[idx] = null
	var p := _se_players[idx]
	if not p.playing:
		p.stream = null
		_se_logic_channels[idx] = -1
		return
	if fade_out_ms > 0:
		var tw := create_tween()
		tw.tween_property(p, "volume_db", SILENT_DB, float(fade_out_ms) / 1000.0)
		tw.tween_callback(func() -> void:
			p.stop()
			p.stream = null
			_se_logic_channels[idx] = -1
		)
		_se_fade_tweens[idx] = tw
	else:
		p.stop()
		p.stream = null
		_se_logic_channels[idx] = -1


func _load_se_stream_cached(core: Object, hex: String) -> AudioStreamOggVorbis:
	if _se_stream_cache.has(hex):
		_touch_se_lru(hex)
		return _se_stream_cache[hex] as AudioStreamOggVorbis
	var bytes: PackedByteArray = core.call("take_audio_bytes", hex)
	if bytes.is_empty():
		return null
	var stream := AudioStreamOggVorbis.load_from_buffer(bytes)
	if stream == null:
		push_error("AudioPool: 解码 SE Ogg 失败 (%s)" % hex)
		return null
	# 仅缓存短小 SE（<= 256 KB 压缩载荷），大环境音直接播不占 LRU
	if bytes.size() <= 256 * 1024:
		_se_stream_cache[hex] = stream
		_touch_se_lru(hex)
		while _se_lru_order.size() > SE_LRU_CAPACITY:
			var victim: String = _se_lru_order.pop_front()
			_se_stream_cache.erase(victim)
	return stream


func _touch_se_lru(hex: String) -> void:
	var idx := _se_lru_order.find(hex)
	if idx >= 0:
		_se_lru_order.remove_at(idx)
	_se_lru_order.push_back(hex)


func _find_se_pool_by_channel(ch: int) -> int:
	for i in range(SE_POOL_SIZE):
		if _se_logic_channels[i] == ch:
			return i
	return -1


func _allocate_se_pool_slot(ch: int) -> int:
	# 1. 优先复用已绑定同逻辑通道的槽位
	var existing := _find_se_pool_by_channel(ch)
	if existing >= 0:
		return existing
	# 2. 找空闲槽位
	for i in range(SE_POOL_SIZE):
		if not _se_players[i].playing:
			return i
	# 3. 抢占最早触发的非循环槽位
	var best_idx := -1
	var best_seq := 0x7FFFFFFF
	for i in range(SE_POOL_SIZE):
		if (not _se_looped[i]) and _se_use_seq[i] < best_seq:
			best_seq = _se_use_seq[i]
			best_idx = i
	if best_idx >= 0:
		return best_idx
	# 4. 全为循环槽时抢占最早触发槽位
	best_idx = 0
	best_seq = _se_use_seq[0]
	for i in range(1, SE_POOL_SIZE):
		if _se_use_seq[i] < best_seq:
			best_seq = _se_use_seq[i]
			best_idx = i
	return best_idx


func _refresh_all_volumes() -> void:
	if _bgm_player != null:
		_bgm_player.volume_db = _linear_to_db_safe(_master_vol * _bgm_vol)
	if _voice_player != null:
		_voice_player.volume_db = _linear_to_db_safe(_master_vol * _voice_vol)
	for i in range(_se_players.size()):
		var ch := _se_logic_channels[i]
		var vol: float = float(_se_vol_by_ch.get(ch, 1.0))
		_se_players[i].volume_db = _linear_to_db_safe(_master_vol * vol)


func _on_bgm_finished() -> void:
	var tok := _bgm_token
	if not _bgm_looped:
		_bgm_token = 0
		if _core != null and tok > 0:
			_core.call("notify_audio_finished", AUDIO_CH_BGM, tok)


func _on_voice_finished() -> void:
	var tok := _voice_token
	_voice_token = 0
	# 单首 Voice 播完立即释放流内存
	_voice_player.stream = null
	if _core != null and tok > 0:
		_core.call("notify_audio_finished", AUDIO_CH_VOICE, tok)


func _on_se_finished(pool_idx: int) -> void:
	if pool_idx < 0 or pool_idx >= SE_POOL_SIZE:
		return
	if _se_looped[pool_idx]:
		return
	var ch := _se_logic_channels[pool_idx]
	var tok := _se_tokens[pool_idx]
	_se_tokens[pool_idx] = 0
	_se_logic_channels[pool_idx] = -1
	_se_players[pool_idx].stream = null
	if _core != null and ch >= 0 and tok > 0:
		_core.call("notify_audio_finished", ch, tok)


func _linear_to_db_safe(linear: float) -> float:
	if linear <= 0.0001:
		return SILENT_DB
	return linear_to_db(clampf(linear, 0.0001, 1.0))


func _kill_tween(tw: Tween) -> void:
	if tw != null and tw.is_valid():
		tw.kill()
