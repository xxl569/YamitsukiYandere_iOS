//! Godot 4.3 单例运行时节点 `YamitsukiCore`（继承 `Node`）。
//!
//! 严格红线：
//! 1. **全入口 Panic 防火墙**：所有 `#[func]` 与 `exit_tree` 均通过 `firewall` 拦截任意 Rust Panic，
//!    捕获后写入 `last_error`、调 `godot_error!()` 并触发 `runtime_error(message: GString)` 信号；
//! 2. **方案 A 强类型纹理/音频交付**：绝不经大 `Dictionary` 拷贝图片/AM2/OGG 字节，
//!    统一提供 `get_obj_texture` / `get_am2_texture` / `get_mask_texture` / `take_audio_bytes`；
//! 3. **Straight Alpha & AM2 原地 `update()`**：严检 `Format::RGB8`/`Format::RGBA8`/`Format::L8`（不预乘），
//!    AM2 同尺寸同格式直接 `tex.update(&img)` 零重建；
//! 4. **0 RID 泄漏**：`exit_tree` 主动调用 `shutdown()` 释放全部 `Gd<ImageTexture>` 与 `join` 后台线程。

use std::path::PathBuf;

use gal_core::audio::AudioOp;
use gal_core::media::mal::MaskImage;
use gal_core::media::{DecodedImage, PixelFormat};
use gal_core::save::{bytes_to_hex, hex_to_bytes};
use gal_core::vm::catalog::GalleryCategory;
use godot::classes::{image::Format, INode, Image, ImageTexture, Node};
use godot::prelude::*;

use crate::controller::{BridgeController, PlayMode, SettingsPatch, TokenizedAudioOp};
use crate::firewall::{guard_call, guard_result};

/// Godot 4.3 单一真相源核心节点。
#[derive(GodotClass)]
#[class(base=Node)]
pub struct YamitsukiCore {
    base: Base<Node>,
    controller: BridgeController<Gd<ImageTexture>>,
}

#[godot_api]
impl INode for YamitsukiCore {
    fn init(base: Base<Node>) -> Self {
        Self {
            base,
            controller: BridgeController::new(),
        }
    }

    fn exit_tree(&mut self) {
        let _ = guard_call("exit_tree", || {
            self.controller.shutdown();
        });
    }
}

#[godot_api]
impl YamitsukiCore {
    /// 运行期错误或 Panic 拦截信号（表现层可绑定友好提示或日志落盘）。
    #[signal]
    fn runtime_error(message: GString);

    /// 回想场景播放完毕自动通知信号（表现层自动返回画廊/回想菜单）。
    #[signal]
    fn recollection_ended();

    /// 按「`user_root` → `game_data/` → `assets/`」三级探测并挂载封包，存档默认落于 `user_root/saves`。
    #[func]
    pub fn mount_game_dir(&mut self, user_root: GString) -> Dictionary {
        self.mount_game_dir_with_save(user_root, GString::new())
    }

    /// 挂载游戏资产目录并显式指定独立存档目录（便于移动端 `user://saves` 与只读资产目录物理分离）。
    #[func]
    pub fn mount_game_dir_with_save(
        &mut self,
        user_root: GString,
        save_dir: GString,
    ) -> Dictionary {
        let root_s = user_root.to_string();
        let save_s = save_dir.to_string();
        let save_override = if save_s.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(save_s))
        };

        match guard_result("mount_game_dir", || {
            self.controller.mount_game_dir(&root_s, save_override)
        }) {
            Ok(info) => {
                let mut d = Dictionary::new();
                d.set("ok", true);
                d.set("resolved_dir", info.resolved_dir.to_string_lossy().as_ref());
                d.set("save_dir", info.save_dir.to_string_lossy().as_ref());
                d.set("cg_count", info.cg_count as i64);
                d.set("anim_count", info.anim_count as i64);
                d.set("mask_count", info.mask_count as i64);
                d.set("gallery_group_count", info.gallery_group_count as i64);
                d.set("recollection_count", info.recollection_count as i64);
                d.set("bgm_count", info.bgm_count as i64);
                d.set("session_gen", info.session_gen as i64);
                d
            }
            Err(err) => {
                self.report_error(&err);
                let mut d = Dictionary::new();
                d.set("ok", false);
                d.set("error", err.as_str());
                d
            }
        }
    }

    /// 启动主线新游戏（`seen1000.sdt`）。
    #[func]
    pub fn start_new_game(&mut self) -> bool {
        match guard_result("start_new_game", || self.controller.start_new_game()) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 进入指定回想场景（`scene_id` 为 `1..=26`）。
    #[func]
    pub fn enter_recollection(&mut self, scene_id: i32) -> bool {
        if scene_id <= 0 {
            self.report_error(&format!("非法回想编号: {scene_id}"));
            return false;
        }
        match guard_result("enter_recollection", || {
            self.controller.enter_recollection(scene_id as u32)
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 在 AM2 槽 0 直接启动指定背景动画（如标题页 `TitleBG.am2`）。
    #[func]
    pub fn start_title_am2(&mut self, asset_name: GString) -> bool {
        let raw = asset_name.to_string();
        match guard_result("start_title_am2", || {
            self.controller
                .start_am2_on_slot(0, None, raw.as_bytes(), true)
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 重置当前单局状态并清空 GPU/AM2 缓存（保留全局进度）。
    #[func]
    pub fn reset_game(&mut self) -> bool {
        match guard_result("reset_game", || self.controller.reset_game()) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 推进一帧 VM、补间与 AM2 环形帧，返回轻量 `DirtyFlags` 位掩码（`u32` 转 `i64`）。
    #[func]
    pub fn tick(&mut self, delta_sec: f64) -> i64 {
        let res = guard_result("tick", || self.controller.tick(delta_sec));
        let ended = self.controller.take_recollection_ended_flag();
        if ended {
            self.base_mut().emit_signal("recollection_ended", &[]);
        }
        match res {
            Ok(flags) => flags.bits() as i64,
            Err(err) => {
                self.report_error(&err);
                0
            }
        }
    }

    /// 拉取增量脏 OBJ 槽位与过渡/震动摘要（纯 POD 轻量结构，绝不含像素字节）。
    #[func]
    pub fn take_stage_deltas(&mut self) -> Dictionary {
        match guard_result("take_stage_deltas", || self.controller.take_stage_deltas()) {
            Ok(batch) => {
                let mut objs = Array::<Dictionary>::new();
                for o in &batch.dirty_objects {
                    let mut od = Dictionary::new();
                    od.set("slot", o.slot as i64);
                    od.set("loaded", o.loaded);
                    od.set("visible", o.visible);
                    od.set("asset_raw_hex", o.asset_raw_hex.as_str());
                    od.set("is_am2", o.is_am2);
                    od.set("am2_slot", o.am2_slot.map(|v| v as i64).unwrap_or(-1));
                    od.set("x", o.x as i64);
                    od.set("y", o.y as i64);
                    od.set("offset_x", o.offset_x as i64);
                    od.set("offset_y", o.offset_y as i64);
                    od.set("width", o.width as i64);
                    od.set("height", o.height as i64);
                    od.set("src_x", o.src_rect[0] as i64);
                    od.set("src_y", o.src_rect[1] as i64);
                    od.set("src_w", o.src_rect[2] as i64);
                    od.set("src_h", o.src_rect[3] as i64);
                    od.set("alpha", o.alpha as i64);
                    od.set("z_order", o.z_order as i64);
                    od.set(
                        "color",
                        Color::from_rgba8(
                            o.color_rgba[0],
                            o.color_rgba[1],
                            o.color_rgba[2],
                            o.color_rgba[3],
                        ),
                    );
                    od.set("skin_variant", o.skin_variant as i64);
                    od.set("shake_dx", o.shake_dx as i64);
                    od.set("shake_dy", o.shake_dy as i64);
                    if let Some(ref txt) = o.text_content {
                        od.set("text_content", txt.as_str());
                    }
                    if let Some(nv) = o.num_value {
                        od.set("num_value", nv as i64);
                    }
                    objs.push(&od);
                }

                let mut tr = Dictionary::new();
                tr.set("active", batch.transition.active);
                tr.set("kind", batch.transition.kind);
                tr.set("mask_raw_hex", batch.transition.mask_raw_hex.as_str());
                tr.set("progress", batch.transition.progress as f64);
                tr.set("fade_active", batch.transition.fade_active);
                tr.set(
                    "fade_color",
                    Color::from_rgba8(
                        batch.transition.fade_rgb[0],
                        batch.transition.fade_rgb[1],
                        batch.transition.fade_rgb[2],
                        (batch.transition.fade_alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
                    ),
                );
                tr.set("fade_alpha", batch.transition.fade_alpha as f64);
                tr.set("screen_shake_dx", batch.transition.screen_shake_dx as i64);
                tr.set("screen_shake_dy", batch.transition.screen_shake_dy as i64);

                let mut root = Dictionary::new();
                root.set("ok", true);
                root.set("session_gen", batch.session_gen as i64);
                root.set("objects", objs);
                root.set("transition", tr);
                root
            }
            Err(err) => {
                self.report_error(&err);
                let mut d = Dictionary::new();
                d.set("ok", false);
                d.set("error", err.as_str());
                d
            }
        }
    }

    /// 强类型获取指定 OBJ 槽位静态图 GPU 纹理（Straight Alpha，上传后立刻释放 CPU 缓冲并解除 `gal_core` Pinned）。
    #[func]
    pub fn get_obj_texture(&mut self, slot: i32) -> Option<Gd<ImageTexture>> {
        if slot < 0 || slot > u16::MAX as i32 {
            self.report_error(&format!("OBJ 槽位越界: {slot}"));
            return None;
        }
        match guard_result("get_obj_texture", || {
            self.controller
                .get_obj_texture(slot as u16, upload_decoded_image)
        }) {
            Ok(opt) => opt,
            Err(err) => {
                self.report_error(&err);
                None
            }
        }
    }

    /// 强类型按资产键获取静态图 GPU 纹理（复用同一 `GpuTextureLru`，供画廊缩略图/大图鉴赏调用）。
    #[func]
    pub fn get_asset_texture(
        &mut self,
        asset_key: GString,
        skin_variant: i32,
    ) -> Option<Gd<ImageTexture>> {
        let key_s = asset_key.to_string();
        let skin = skin_variant.max(0) as u16;
        match guard_result("get_asset_texture", || {
            let raw = resolve_key_bytes(&key_s)?;
            self.controller
                .get_asset_texture(&raw, skin, upload_decoded_image)
        }) {
            Ok(opt) => opt,
            Err(err) => {
                self.report_error(&err);
                None
            }
        }
    }

    /// 强类型获取指定 AM2 槽位（`0..4`）GPU 纹理（同尺寸同格式原地 `tex.update(&img)` 零重建）。
    #[func]
    pub fn get_am2_texture(&mut self, slot: i32) -> Option<Gd<ImageTexture>> {
        if slot < 0 {
            self.report_error(&format!("AM2 槽位越界: {slot}"));
            return None;
        }
        match guard_result("get_am2_texture", || {
            self.controller.get_am2_texture(
                slot as usize,
                upload_decoded_image,
                update_image_texture,
            )
        }) {
            Ok(opt) => opt,
            Err(err) => {
                self.report_error(&err);
                None
            }
        }
    }

    /// 强类型获取 `.mal` 过渡遮罩 `L8` 灰度纹理（`asset_key` 支持 hex 或原始文件名）。
    #[func]
    pub fn get_mask_texture(&mut self, asset_key: GString) -> Option<Gd<ImageTexture>> {
        let key_s = asset_key.to_string();
        match guard_result("get_mask_texture", || {
            let raw = resolve_key_bytes(&key_s)?;
            self.controller.get_mask_texture(&raw, upload_mask_image)
        }) {
            Ok(opt) => opt,
            Err(err) => {
                self.report_error(&err);
                None
            }
        }
    }

    /// 取出待消费的音频增量指令列表（`play_bgm`/`play_voice`/`play_se` 均附带单调递增 `play_token`）。
    #[func]
    pub fn take_audio_ops(&mut self) -> Array<Dictionary> {
        match guard_result("take_audio_ops", || {
            self.controller.take_audio_ops_tokenized()
        }) {
            Ok(ops) => {
                let mut arr = Array::<Dictionary>::new();
                for op in ops {
                    arr.push(&audio_op_to_dict(&op));
                }
                arr
            }
            Err(err) => {
                self.report_error(&err);
                Array::new()
            }
        }
    }

    /// 音频播放结束回调：校验 `(channel, play_token)`，过期令牌直接忽略返回 `false`。
    #[func]
    pub fn notify_audio_finished(&mut self, channel: i32, play_token: i64) -> bool {
        if play_token <= 0 {
            return false;
        }
        match guard_result("notify_audio_finished", || {
            self.controller
                .notify_audio_finished(channel, play_token as u64)
        }) {
            Ok(matched) => matched,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 强类型按十六进制或原始名读取 `.ogg` 音频裸字节（零大字典拷贝）。
    #[func]
    pub fn take_audio_bytes(&mut self, asset_raw_hex: GString) -> PackedByteArray {
        let key_s = asset_raw_hex.to_string();
        match guard_result("take_audio_bytes", || {
            let raw = resolve_key_bytes(&key_s)?;
            let Some(bytes) = self.controller.read_audio_bytes(&raw)? else {
                return Ok(PackedByteArray::new());
            };
            Ok(PackedByteArray::from(bytes))
        }) {
            Ok(arr) => arr,
            Err(err) => {
                self.report_error(&err);
                PackedByteArray::new()
            }
        }
    }

    /// 拉取当前轻量 UI 状态快照（对话、说话人、选项、播放模式、设置、代际号）。
    #[func]
    pub fn get_ui_snapshot(&mut self) -> Dictionary {
        match guard_call("get_ui_snapshot", || self.controller.get_ui_snapshot()) {
            Ok(snap) => {
                let mut choices = Array::<Dictionary>::new();
                for c in &snap.choices {
                    let mut cd = Dictionary::new();
                    cd.set("index", c.index as i64);
                    cd.set("text", c.text.as_str());
                    cd.set("enabled", c.enabled);
                    choices.push(&cd);
                }
                let mut settings = Dictionary::new();
                settings.set("master_volume", snap.settings.master_volume as i64);
                settings.set("bgm_volume", snap.settings.bgm_volume as i64);
                settings.set("se_volume", snap.settings.se_volume as i64);
                settings.set("voice_volume", snap.settings.voice_volume as i64);
                settings.set("text_speed", snap.settings.text_speed as i64);
                settings.set("auto_speed", snap.settings.auto_speed as i64);
                settings.set("skip_unread", snap.settings.skip_unread);
                settings.set("skin_tone_mode", snap.settings.skin_tone_mode as i64);

                let mut d = Dictionary::new();
                d.set("mounted", snap.mounted);
                d.set("session_gen", snap.session_gen as i64);
                d.set("wait_state", snap.wait_state);
                d.set("play_mode", snap.play_mode);
                d.set("dialogue_visible", snap.dialogue_visible);
                d.set("window_mode", snap.window_mode as i64);
                d.set("speaker", snap.speaker.as_str());
                d.set("text", snap.text.as_str());
                d.set("visible_chars", snap.visible_chars as i64);
                d.set("total_chars", snap.total_chars as i64);
                d.set("msg_idx", snap.msg_idx as i64);
                d.set("instant_reveal", snap.instant_reveal);
                d.set("is_read", snap.is_read);
                d.set("choices", choices);
                d.set("rollback_depth", snap.rollback_depth as i64);
                d.set("can_save", snap.can_save);
                d.set("in_recollection", snap.in_recollection);
                d.set("game_end_requested", snap.game_end_requested);
                d.set("unlock_all_override", snap.unlock_all_override);
                d.set("settings", settings);
                d
            }
            Err(err) => {
                self.report_error(&err);
                let mut d = Dictionary::new();
                d.set("mounted", false);
                d.set("error", err.as_str());
                d
            }
        }
    }

    /// 玩家点击舞台推进翻页。
    #[func]
    pub fn on_stage_tap(&mut self) -> bool {
        match guard_result("on_stage_tap", || self.controller.on_stage_tap()) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 玩家提交分支选项。
    #[func]
    pub fn on_choice_selected(&mut self, idx: i32) -> bool {
        if idx < 0 {
            self.report_error(&format!("非法选项索引: {idx}"));
            return false;
        }
        match guard_result("on_choice_selected", || {
            self.controller.on_choice_selected(idx as usize)
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 从 64 步 Safe-Point 回滚环退回上一句。
    #[func]
    pub fn rollback_step(&mut self) -> bool {
        match guard_result("rollback_step", || self.controller.rollback_step()) {
            Ok(ok) => ok,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 切换播放模式（`"normal"` / `"auto"` / `"skip_read"` / `"skip_all"`）。
    #[func]
    pub fn set_play_mode(&mut self, mode: GString) -> bool {
        let mode_s = mode.to_string();
        match guard_result("set_play_mode", || {
            let parsed = PlayMode::parse(&mode_s)?;
            self.controller.set_play_mode(parsed)
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 逻辑索引存档。
    #[func]
    pub fn save_slot(&mut self, slot: i32) -> bool {
        if slot < 0 {
            self.report_error(&format!("非法存档槽位: {slot}"));
            return false;
        }
        match guard_result("save_slot", || {
            self.controller.save_slot(slot as u32).map(|_| ())
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 逻辑索引读档。
    #[func]
    pub fn load_slot(&mut self, slot: i32) -> bool {
        if slot < 0 {
            self.report_error(&format!("非法读档槽位: {slot}"));
            return false;
        }
        match guard_result("load_slot", || {
            self.controller.load_slot(slot as u32).map(|_| ())
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 列出全部已存在存档槽位摘要。
    #[func]
    pub fn list_saves(&mut self) -> Array<Dictionary> {
        match guard_result("list_saves", || self.controller.list_saves()) {
            Ok(list) => {
                let mut arr = Array::<Dictionary>::new();
                for s in list {
                    let mut d = Dictionary::new();
                    d.set("slot", s.slot as i64);
                    d.set("saved_at_unix", s.saved_at_unix as i64);
                    d.set("chapter_title", s.chapter_title.as_str());
                    d.set("speaker", s.speaker.as_str());
                    d.set("preview_text", s.preview_text.as_str());
                    arr.push(&d);
                }
                arr
            }
            Err(err) => {
                self.report_error(&err);
                Array::new()
            }
        }
    }

    /// 拉取履历环记录。
    #[func]
    pub fn get_backlog(&mut self) -> Array<Dictionary> {
        match guard_result("get_backlog", || self.controller.get_backlog()) {
            Ok(list) => {
                let mut arr = Array::<Dictionary>::new();
                for e in list {
                    let mut d = Dictionary::new();
                    d.set("speaker", e.speaker.as_str());
                    d.set("text", e.text.as_str());
                    d.set(
                        "voice_raw_hex",
                        e.voice_raw
                            .as_deref()
                            .map(bytes_to_hex)
                            .unwrap_or_default()
                            .as_str(),
                    );
                    d.set("script_raw_hex", bytes_to_hex(&e.script_raw).as_str());
                    d.set("msg_idx", e.msg_idx as i64);
                    arr.push(&d);
                }
                arr
            }
            Err(err) => {
                self.report_error(&err);
                Array::new()
            }
        }
    }

    /// 重播指定履历句语音。
    #[func]
    pub fn replay_voice(&mut self, voice_key: GString) -> bool {
        let key_s = voice_key.to_string();
        match guard_result("replay_voice", || self.controller.replay_voice(&key_s)) {
            Ok(ok) => ok,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 拉取画廊 CG 目录视图（无损融合 `unlock_all_override`）。
    #[func]
    pub fn get_gallery_catalog(&mut self) -> Array<Dictionary> {
        match guard_result("get_gallery_catalog", || {
            self.controller.get_gallery_catalog()
        }) {
            Ok(groups) => {
                let mut arr = Array::<Dictionary>::new();
                for g in groups {
                    let mut items = Array::<Dictionary>::new();
                    for it in &g.items {
                        let mut id = Dictionary::new();
                        id.set("sub_index", it.item.sub_index as i64);
                        id.set(
                            "asset_file_hex",
                            bytes_to_hex(&it.item.asset_file_raw).as_str(),
                        );
                        id.set("is_am2", it.item.is_am2);
                        id.set("unlocked", it.unlocked);
                        id.set("naturally_unlocked", it.naturally_unlocked);
                        items.push(&id);
                    }
                    let mut gd = Dictionary::new();
                    gd.set("gallery_no", g.gallery_no as i64);
                    gd.set(
                        "category",
                        match g.category {
                            GalleryCategory::Ev => "ev",
                            GalleryCategory::Ic => "ic",
                            GalleryCategory::Te => "te",
                            GalleryCategory::Other => "other",
                        },
                    );
                    gd.set("has_skin_toggle", g.has_skin_toggle);
                    gd.set("unlocked", g.unlocked);
                    gd.set("naturally_unlocked", g.naturally_unlocked);
                    gd.set("unlocked_count", g.unlocked_count as i64);
                    gd.set("total_count", g.total_count as i64);
                    gd.set("items", items);
                    arr.push(&gd);
                }
                arr
            }
            Err(err) => {
                self.report_error(&err);
                Array::new()
            }
        }
    }

    /// 拉取回想场景目录视图（无损融合 `unlock_all_override`）。
    #[func]
    pub fn get_recollection_catalog(&mut self) -> Array<Dictionary> {
        match guard_result("get_recollection_catalog", || {
            self.controller.get_recollection_catalog()
        }) {
            Ok(list) => {
                let mut arr = Array::<Dictionary>::new();
                for r in list {
                    let mut d = Dictionary::new();
                    d.set("memory_no", r.entry.memory_no as i64);
                    d.set("target_seen_no", r.entry.target_seen_no as i64);
                    d.set(
                        "target_script_hex",
                        bytes_to_hex(&r.entry.target_script_raw).as_str(),
                    );
                    d.set("unlocked", r.unlocked);
                    d.set("naturally_unlocked", r.naturally_unlocked);
                    arr.push(&d);
                }
                arr
            }
            Err(err) => {
                self.report_error(&err);
                Array::new()
            }
        }
    }

    /// 拉取 BGM 曲目目录视图。
    #[func]
    pub fn get_bgm_catalog(&mut self) -> Array<Dictionary> {
        match guard_result("get_bgm_catalog", || self.controller.get_bgm_catalog()) {
            Ok(list) => {
                let mut arr = Array::<Dictionary>::new();
                for b in list {
                    let mut d = Dictionary::new();
                    d.set("index", b.entry.index as i64);
                    d.set("display_name", b.entry.display_name.as_str());
                    d.set("file_raw_hex", bytes_to_hex(&b.entry.file_raw).as_str());
                    d.set("size", b.entry.size as i64);
                    d.set("unlocked", b.unlocked);
                    arr.push(&d);
                }
                arr
            }
            Err(err) => {
                self.report_error(&err);
                Array::new()
            }
        }
    }

    /// 更新系统设置并原子落盘 `global.json`。
    #[func]
    pub fn set_settings(&mut self, cfg: Dictionary) -> bool {
        match guard_result("set_settings", || {
            let patch = SettingsPatch {
                unlock_all_override: dict_opt_bool(&cfg, "unlock_all_override"),
                master_volume: dict_opt_u8(&cfg, "master_volume"),
                bgm_volume: dict_opt_u8(&cfg, "bgm_volume"),
                se_volume: dict_opt_u8(&cfg, "se_volume"),
                voice_volume: dict_opt_u8(&cfg, "voice_volume"),
                text_speed: dict_opt_i32(&cfg, "text_speed"),
                auto_speed: dict_opt_i32(&cfg, "auto_speed"),
                skip_unread: dict_opt_bool(&cfg, "skip_unread"),
                skin_tone_mode: dict_opt_i32(&cfg, "skin_tone_mode"),
            };
            self.controller.set_settings(patch)
        }) {
            Ok(()) => true,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 切后台保护：切回 `PlayMode::Normal` 并原子落盘 `global.json`。
    #[func]
    pub fn flush_global_save(&mut self) -> bool {
        match guard_result("flush_global_save", || self.controller.flush_global_save()) {
            Ok(saved) => saved,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 切换调试开关（默认关闭；未开启时 `start_script_debug` 直接拒绝）。
    #[func]
    pub fn set_debug_mode(&mut self, enabled: bool) {
        if let Err(err) = guard_call("set_debug_mode", || {
            self.controller.set_debug_mode(enabled);
        }) {
            self.report_error(&err);
        }
    }

    /// 调试模式直跳脚本与标签（未开启 `debug_mode` 直接拒绝返回 `false`）。
    #[func]
    pub fn start_script_debug(&mut self, script_name: GString, label_name: GString) -> bool {
        let script_s = script_name.to_string();
        let label_s = label_name.to_string();
        match guard_result("start_script_debug", || {
            let script_raw = resolve_key_bytes(&script_s)?;
            let label_raw = resolve_key_bytes(&label_s)?;
            let label_opt = if label_raw.is_empty() {
                None
            } else {
                Some(label_raw.as_slice())
            };
            self.controller.start_script_debug(&script_raw, label_opt)
        }) {
            Ok(ok) => ok,
            Err(err) => {
                self.report_error(&err);
                false
            }
        }
    }

    /// 返回调试运行指标字典。
    #[func]
    pub fn get_debug_metrics(&mut self) -> Dictionary {
        match guard_call("get_debug_metrics", || self.controller.get_debug_metrics()) {
            Ok(m) => {
                let mut d = Dictionary::new();
                d.set("script_raw", m.script_raw.as_str());
                d.set("opcode_idx", m.opcode_idx as i64);
                d.set("call_stack_depth", m.call_stack_depth as i64);
                d.set("active_obj_count", m.active_obj_count as i64);
                d.set("gpu_used_bytes", m.gpu_used_bytes as i64);
                d.set("am2_used_bytes", m.am2_used_bytes as i64);
                d.set("session_gen", m.session_gen as i64);
                d
            }
            Err(err) => {
                self.report_error(&err);
                Dictionary::new()
            }
        }
    }

    /// 响应 iOS 低内存回调：立即释放全部非活跃 GPU/CPU 纹理缓存，返回释放字节数。
    #[func]
    pub fn notify_memory_warning(&mut self) -> i64 {
        match guard_call("notify_memory_warning", || {
            self.controller.notify_memory_warning() as i64
        }) {
            Ok(freed) => freed,
            Err(err) => {
                self.report_error(&err);
                0
            }
        }
    }

    /// 返回当前代际号 `session_gen`。
    #[func]
    pub fn get_session_gen(&mut self) -> i64 {
        guard_call("get_session_gen", || self.controller.session_gen() as i64).unwrap_or(0)
    }

    /// 返回最近一次运行期错误信息。
    #[func]
    pub fn get_last_error(&mut self) -> GString {
        guard_call("get_last_error", || {
            GString::from(self.controller.last_error())
        })
        .unwrap_or_default()
    }

    /// 显式关闭释放全部 GPU 纹理与后台线程（`exit_tree` 亦自动调用）。
    #[func]
    pub fn shutdown(&mut self) {
        if let Err(err) = guard_call("shutdown", || {
            self.controller.shutdown();
        }) {
            self.report_error(&err);
        }
    }

    fn report_error(&mut self, msg: &str) {
        self.controller.record_error(msg);
        godot_error!("YamitsukiCore: {msg}");
        let gmsg = GString::from(msg);
        self.base_mut()
            .emit_signal("runtime_error", &[gmsg.to_variant()]);
    }
}

/// 在 Godot 主线程上传 `DecodedImage` 为 `ImageTexture`（Straight Alpha，显式不预乘）。
fn upload_decoded_image(img: &DecodedImage) -> std::result::Result<Gd<ImageTexture>, String> {
    if img.width == 0 || img.height == 0 || img.pixels.is_empty() {
        return Err("待上传图像尺寸或像素缓冲为空".to_string());
    }
    let expected = img.byte_len();
    if img.pixels.len() != expected {
        return Err(format!(
            "待上传像素长度不匹配: actual={} != expected={}",
            img.pixels.len(),
            expected
        ));
    }
    let fmt = match img.format {
        PixelFormat::Rgb8 => Format::RGB8,
        PixelFormat::Rgba8 => Format::RGBA8,
    };
    let packed = PackedByteArray::from(img.pixels.as_slice());
    let godot_img =
        Image::create_from_data(img.width as i32, img.height as i32, false, fmt, &packed)
            .ok_or_else(|| "Image::create_from_data 失败".to_string())?;
    drop(packed);
    ImageTexture::create_from_image(&godot_img)
        .ok_or_else(|| "ImageTexture::create_from_image 失败".to_string())
}

/// AM2 同尺寸同格式原地 `update()`（零重建纹理，显式不预乘 Straight Alpha）。
fn update_image_texture(
    tex: &mut Gd<ImageTexture>,
    img: &DecodedImage,
) -> std::result::Result<(), String> {
    let w = img.width as i32;
    let h = img.height as i32;
    let fmt = match img.format {
        PixelFormat::Rgb8 => Format::RGB8,
        PixelFormat::Rgba8 => Format::RGBA8,
    };
    if tex.get_width() != w || tex.get_height() != h {
        return Err(format!(
            "AM2 原地 update 尺寸不匹配: tex={}x{}, frame={}x{}",
            tex.get_width(),
            tex.get_height(),
            w,
            h
        ));
    }
    let packed = PackedByteArray::from(img.pixels.as_slice());
    let godot_img = Image::create_from_data(w, h, false, fmt, &packed)
        .ok_or_else(|| "AM2 update Image::create_from_data 失败".to_string())?;
    drop(packed);
    tex.update(&godot_img);
    Ok(())
}

/// 上传 `.mal` 灰度过渡遮罩为 `Format::L8` 的 `ImageTexture`。
fn upload_mask_image(mask: &MaskImage) -> std::result::Result<Gd<ImageTexture>, String> {
    if mask.width == 0 || mask.height == 0 || mask.l8.is_empty() {
        return Err("遮罩图像为空".to_string());
    }
    let packed = PackedByteArray::from(mask.l8.as_slice());
    let godot_img = Image::create_from_data(
        mask.width as i32,
        mask.height as i32,
        false,
        Format::L8,
        &packed,
    )
    .ok_or_else(|| "Mask Image::create_from_data(L8) 失败".to_string())?;
    drop(packed);
    ImageTexture::create_from_image(&godot_img)
        .ok_or_else(|| "Mask ImageTexture::create_from_image 失败".to_string())
}

/// 兼容十六进制键（推荐无损）与 ASCII 文件名键解析。
fn resolve_key_bytes(key: &str) -> std::result::Result<Vec<u8>, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(hex) = trimmed.strip_prefix("hex:") {
        return hex_to_bytes(hex).map_err(|e| format!("无效 hex 资产键: {e}"));
    }
    let looks_hex = trimmed.len() >= 2
        && trimmed.len() % 2 == 0
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        && !trimmed.contains('.');
    if looks_hex {
        if let Ok(decoded) = hex_to_bytes(trimmed) {
            return Ok(decoded);
        }
    }
    Ok(trimmed.as_bytes().to_vec())
}

fn audio_op_to_dict(item: &TokenizedAudioOp) -> Dictionary {
    let mut d = Dictionary::new();
    match &item.op {
        AudioOp::PlayBgm {
            asset_raw,
            volume,
            looped,
            fade_in_ms,
        } => {
            d.set("op", "play_bgm");
            d.set("channel", item.channel.unwrap_or(1001) as i64);
            d.set("play_token", item.play_token as i64);
            d.set("asset_raw_hex", bytes_to_hex(asset_raw).as_str());
            d.set("volume", *volume as i64);
            d.set("looped", *looped);
            d.set("fade_in_ms", *fade_in_ms as i64);
        }
        AudioOp::StopBgm { fade_out_ms } => {
            d.set("op", "stop_bgm");
            d.set("fade_out_ms", *fade_out_ms as i64);
        }
        AudioOp::SetBgmVolume { volume } => {
            d.set("op", "set_bgm_volume");
            d.set("volume", *volume as i64);
        }
        AudioOp::PlayVoice {
            char_id,
            asset_raw,
            volume,
            is_test,
        } => {
            d.set("op", "play_voice");
            d.set("channel", item.channel.unwrap_or(1002) as i64);
            d.set("play_token", item.play_token as i64);
            d.set("char_id", *char_id as i64);
            d.set("asset_raw_hex", bytes_to_hex(asset_raw).as_str());
            d.set("volume", *volume as i64);
            d.set("is_test", *is_test);
        }
        AudioOp::StopVoice => {
            d.set("op", "stop_voice");
        }
        AudioOp::SetVoiceVolume { char_id, volume } => {
            d.set("op", "set_voice_volume");
            d.set("char_id", *char_id as i64);
            d.set("volume", *volume as i64);
        }
        AudioOp::PlaySe {
            channel,
            asset_raw,
            volume,
            looped,
            fade_in_ms,
        } => {
            d.set("op", "play_se");
            d.set("channel", *channel as i64);
            d.set("play_token", item.play_token as i64);
            d.set("asset_raw_hex", bytes_to_hex(asset_raw).as_str());
            d.set("volume", *volume as i64);
            d.set("looped", *looped);
            d.set("fade_in_ms", *fade_in_ms as i64);
        }
        AudioOp::StopSe {
            channel,
            fade_out_ms,
        } => {
            d.set("op", "stop_se");
            d.set("channel", *channel as i64);
            d.set("fade_out_ms", *fade_out_ms as i64);
        }
        AudioOp::SetSeVolume { channel, volume } => {
            d.set("op", "set_se_volume");
            d.set("channel", *channel as i64);
            d.set("volume", *volume as i64);
        }
        AudioOp::SetMasterVolume { volume } => {
            d.set("op", "set_master_volume");
            d.set("volume", *volume as i64);
        }
        AudioOp::StopAll => {
            d.set("op", "stop_all");
        }
    }
    d
}

fn dict_opt_bool(d: &Dictionary, key: &str) -> Option<bool> {
    d.get(key).and_then(|v| v.try_to::<bool>().ok())
}

fn dict_opt_i32(d: &Dictionary, key: &str) -> Option<i32> {
    d.get(key)
        .and_then(|v| v.try_to::<i64>().ok())
        .map(|n| n.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}

fn dict_opt_u8(d: &Dictionary, key: &str) -> Option<u8> {
    d.get(key)
        .and_then(|v| v.try_to::<i64>().ok())
        .map(|n| n.clamp(0, 100) as u8)
}
