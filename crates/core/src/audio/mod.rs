//! 音频状态机（BGM + Voice + SE ≤128 槽）与增量 `AudioOp` 操作队列。
//!
//! 快照仅保存资源原始字节键与播放参数（零音频句柄/裸指针），
//! 状态变更统一推入 `pending_ops` 并置位 `DirtyFlags::AUDIO` 供 Godot 音频池消费。

use crate::stage::DirtyFlags;

/// 最大并发 SE/通用音频通道槽位数。
pub const MAX_SE_CHANNELS: usize = 128;

/// 音频增量指令（供上层 Godot 音频播放器逐条消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioOp {
    /// 播放 BGM。
    PlayBgm {
        asset_raw: Vec<u8>,
        volume: u8,
        looped: bool,
        fade_in_ms: u32,
    },
    /// 停止 BGM。
    StopBgm { fade_out_ms: u32 },
    /// 调整 BGM 音量（0..=100）。
    SetBgmVolume { volume: u8 },
    /// 播放角色语音。
    PlayVoice {
        char_id: u16,
        asset_raw: Vec<u8>,
        volume: u8,
        is_test: bool,
    },
    /// 停止角色语音。
    StopVoice,
    /// 调整角色语音音量（0..=100）。
    SetVoiceVolume { char_id: u16, volume: u8 },
    /// 在指定槽位播放 SE/通用音频。
    PlaySe {
        channel: u16,
        asset_raw: Vec<u8>,
        volume: u8,
        looped: bool,
        fade_in_ms: u32,
    },
    /// 停止指定槽位 SE。
    StopSe { channel: u16, fade_out_ms: u32 },
    /// 调整指定槽位 SE 音量。
    SetSeVolume { channel: u16, volume: u8 },
    /// 调整全局主音量（0..=100）。
    SetMasterVolume { volume: u8 },
    /// 停止全部音频（读档/重置时先清场）。
    StopAll,
}

/// BGM 通道状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgmState {
    pub playing: bool,
    pub asset_raw: Vec<u8>,
    pub volume: u8,
    pub looped: bool,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
}

impl Default for BgmState {
    fn default() -> Self {
        Self {
            playing: false,
            asset_raw: Vec::new(),
            volume: 100,
            looped: true,
            fade_in_ms: 0,
            fade_out_ms: 0,
        }
    }
}

/// 语音通道状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceState {
    pub playing: bool,
    pub char_id: u16,
    pub asset_raw: Vec<u8>,
    pub volume: u8,
    pub stop_on_advance: bool,
    pub voice_link_enabled: bool,
    pub voice_link_volume: u8,
}

impl Default for VoiceState {
    fn default() -> Self {
        Self {
            playing: false,
            char_id: 0,
            asset_raw: Vec::new(),
            volume: 100,
            stop_on_advance: true,
            voice_link_enabled: false,
            voice_link_volume: 100,
        }
    }
}

/// 单个 SE/通用音频通道状态（0..128）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeChannelState {
    pub channel: u16,
    pub playing: bool,
    pub asset_raw: Vec<u8>,
    pub volume: u8,
    pub looped: bool,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
}

impl SeChannelState {
    pub fn empty(channel: u16) -> Self {
        Self {
            channel,
            playing: false,
            asset_raw: Vec::new(),
            volume: 100,
            looped: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
        }
    }
}

/// 可持久化 BGM 快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgmSnapshot {
    pub asset_raw: Vec<u8>,
    pub volume: u8,
    pub looped: bool,
}

/// 可持久化循环环境 SE 快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeSnapshot {
    pub channel: u16,
    pub asset_raw: Vec<u8>,
    pub volume: u8,
    pub looped: bool,
}

/// 音频纯逻辑快照（零指针/零句柄）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioSnapshot {
    pub bgm: Option<BgmSnapshot>,
    pub ambient_se: Vec<SeSnapshot>,
}

/// 音频总状态机。
#[derive(Debug, Clone)]
pub struct AudioState {
    /// 主音量（0..=100）。
    pub master_volume: u8,
    /// BGM 状态。
    pub bgm: BgmState,
    /// 角色语音状态。
    pub voice: VoiceState,
    /// 最近一句语音资源键（供履历记录与重播）。
    pub last_voice_raw: Option<Vec<u8>>,
    /// SE / 通用通道状态池（128 槽）。
    pub se_channels: Vec<SeChannelState>,
    /// 各角色独立语音音量表（默认 100）。
    pub char_voice_volumes: [u8; 32],
    /// 待上层消费的增量操作队列。
    pending_ops: Vec<AudioOp>,
}

impl Default for AudioState {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioState {
    /// 初始化音频状态机。
    pub fn new() -> Self {
        let se_channels = (0..MAX_SE_CHANNELS)
            .map(|i| SeChannelState::empty(i as u16))
            .collect();
        Self {
            master_volume: 100,
            bgm: BgmState::default(),
            voice: VoiceState::default(),
            last_voice_raw: None,
            se_channels,
            char_voice_volumes: [100; 32],
            pending_ops: Vec::new(),
        }
    }

    #[inline]
    fn push_op(&mut self, op: AudioOp, flags: &mut DirtyFlags) {
        self.pending_ops.push(op);
        flags.insert(DirtyFlags::AUDIO);
    }

    /// 拉取并清空待消费的音频增量操作队列。
    pub fn take_ops(&mut self) -> Vec<AudioOp> {
        std::mem::take(&mut self.pending_ops)
    }

    /// 播放 BGM（自动循环）。
    pub fn play_bgm(&mut self, asset_raw: Vec<u8>, flags: &mut DirtyFlags) {
        self.bgm.playing = true;
        self.bgm.asset_raw = asset_raw.clone();
        self.bgm.looped = true;
        let volume = self.bgm.volume;
        let fade_in_ms = self.bgm.fade_in_ms;
        self.push_op(
            AudioOp::PlayBgm {
                asset_raw,
                volume,
                looped: true,
                fade_in_ms,
            },
            flags,
        );
    }

    /// 停止 BGM。
    pub fn stop_bgm(&mut self, flags: &mut DirtyFlags) {
        self.bgm.playing = false;
        self.bgm.asset_raw.clear();
        let fade_out_ms = self.bgm.fade_out_ms;
        self.push_op(AudioOp::StopBgm { fade_out_ms }, flags);
    }

    /// 播放角色语音。
    pub fn play_voice(
        &mut self,
        char_id: u16,
        asset_raw: Vec<u8>,
        is_test: bool,
        flags: &mut DirtyFlags,
    ) {
        let vol = self
            .char_voice_volumes
            .get(char_id as usize)
            .copied()
            .unwrap_or(self.voice.volume);
        self.voice.playing = true;
        self.voice.char_id = char_id;
        self.voice.asset_raw = asset_raw.clone();
        if !is_test && !asset_raw.is_empty() {
            self.last_voice_raw = Some(asset_raw.clone());
        }
        self.push_op(
            AudioOp::PlayVoice {
                char_id,
                asset_raw,
                volume: vol,
                is_test,
            },
            flags,
        );
    }

    /// 停止角色语音。
    pub fn stop_voice(&mut self, flags: &mut DirtyFlags) {
        self.voice.playing = false;
        self.push_op(AudioOp::StopVoice, flags);
    }

    /// 播放指定通道 SE/通用音频。
    pub fn play_se(
        &mut self,
        channel: u16,
        asset_raw: Vec<u8>,
        looped: Option<bool>,
        flags: &mut DirtyFlags,
    ) {
        let idx = channel as usize;
        if idx >= MAX_SE_CHANNELS {
            return;
        }
        let ch = &mut self.se_channels[idx];
        ch.playing = true;
        ch.asset_raw = asset_raw.clone();
        if let Some(lp) = looped {
            ch.looped = lp;
        }
        let volume = ch.volume;
        let is_looped = ch.looped;
        let fade_in_ms = ch.fade_in_ms;
        self.push_op(
            AudioOp::PlaySe {
                channel,
                asset_raw,
                volume,
                looped: is_looped,
                fade_in_ms,
            },
            flags,
        );
    }

    /// 停止指定通道 SE。
    pub fn stop_se(&mut self, channel: u16, flags: &mut DirtyFlags) {
        let idx = channel as usize;
        if idx >= MAX_SE_CHANNELS {
            return;
        }
        let ch = &mut self.se_channels[idx];
        ch.playing = false;
        ch.asset_raw.clear();
        let fade_out_ms = ch.fade_out_ms;
        self.push_op(
            AudioOp::StopSe {
                channel,
                fade_out_ms,
            },
            flags,
        );
    }

    /// 设置指定通道音量（0..=100）。
    pub fn set_channel_volume(&mut self, channel: u16, volume: i32, flags: &mut DirtyFlags) {
        let vol = volume.clamp(0, 100) as u8;
        let idx = channel as usize;
        if idx >= MAX_SE_CHANNELS {
            return;
        }
        self.se_channels[idx].volume = vol;
        self.push_op(AudioOp::SetSeVolume { channel, volume: vol }, flags);
    }

    /// 设置指定通道循环标志。
    pub fn set_channel_repeat(&mut self, channel: u16, looped: bool) {
        let idx = channel as usize;
        if idx < MAX_SE_CHANNELS {
            self.se_channels[idx].looped = looped;
        }
    }

    /// 设置指定通道淡入时间（毫秒）。
    pub fn set_channel_fade_in(&mut self, channel: u16, ms: i32) {
        let idx = channel as usize;
        if idx < MAX_SE_CHANNELS {
            self.se_channels[idx].fade_in_ms = ms.max(0) as u32;
        }
    }

    /// 设置指定通道淡出时间（毫秒）。
    pub fn set_channel_fade_out(&mut self, channel: u16, ms: i32) {
        let idx = channel as usize;
        if idx < MAX_SE_CHANNELS {
            self.se_channels[idx].fade_out_ms = ms.max(0) as u32;
        }
    }

    /// 查询指定通道是否正在播放（供 `CheckAudioPlay` 使用）。
    #[inline]
    pub fn is_channel_playing(&self, channel: u16) -> bool {
        self.se_channels
            .get(channel as usize)
            .map(|c| c.playing)
            .unwrap_or(false)
    }

    /// 上层播放完毕回调：标记指定通道结束播放。
    pub fn notify_channel_finished(&mut self, channel: u16) {
        if let Some(ch) = self.se_channels.get_mut(channel as usize) {
            if !ch.looped {
                ch.playing = false;
            }
        }
    }

    /// 上层播放完毕回调：标记语音结束播放。
    pub fn notify_voice_finished(&mut self) {
        self.voice.playing = false;
    }

    /// 设置主音量。
    pub fn set_master_volume(&mut self, volume: i32, flags: &mut DirtyFlags) {
        let vol = volume.clamp(0, 100) as u8;
        self.master_volume = vol;
        self.push_op(AudioOp::SetMasterVolume { volume: vol }, flags);
    }

    /// 设置指定角色语音音量。
    pub fn set_voice_volume(&mut self, char_id: u16, volume: i32, flags: &mut DirtyFlags) {
        let vol = volume.clamp(0, 100) as u8;
        if let Some(slot) = self.char_voice_volumes.get_mut(char_id as usize) {
            *slot = vol;
        }
        self.voice.volume = vol;
        self.push_op(
            AudioOp::SetVoiceVolume {
                char_id,
                volume: vol,
            },
            flags,
        );
    }

    /// 捕获当前音频快照（仅记录活跃 BGM 与循环环境 SE，零句柄）。
    pub fn capture_snapshot(&self) -> AudioSnapshot {
        let bgm = if self.bgm.playing && !self.bgm.asset_raw.is_empty() {
            Some(BgmSnapshot {
                asset_raw: self.bgm.asset_raw.clone(),
                volume: self.bgm.volume,
                looped: self.bgm.looped,
            })
        } else {
            None
        };
        let mut ambient_se = Vec::new();
        for ch in &self.se_channels {
            if ch.playing && ch.looped && !ch.asset_raw.is_empty() {
                ambient_se.push(SeSnapshot {
                    channel: ch.channel,
                    asset_raw: ch.asset_raw.clone(),
                    volume: ch.volume,
                    looped: ch.looped,
                });
            }
        }
        AudioSnapshot { bgm, ambient_se }
    }

    /// 从快照恢复音频状态（先发 `StopAll`，再重建 BGM 与循环环境 SE）。
    pub fn snap_from_snapshot(&mut self, snap: &AudioSnapshot, flags: &mut DirtyFlags) {
        self.bgm.playing = false;
        self.bgm.asset_raw.clear();
        self.voice.playing = false;
        self.voice.asset_raw.clear();
        for ch in &mut self.se_channels {
            ch.playing = false;
            ch.asset_raw.clear();
            ch.looped = false;
        }
        self.push_op(AudioOp::StopAll, flags);

        if let Some(bgm) = &snap.bgm {
            self.bgm.playing = true;
            self.bgm.asset_raw = bgm.asset_raw.clone();
            self.bgm.volume = bgm.volume;
            self.bgm.looped = bgm.looped;
            self.push_op(
                AudioOp::PlayBgm {
                    asset_raw: bgm.asset_raw.clone(),
                    volume: bgm.volume,
                    looped: bgm.looped,
                    fade_in_ms: 0,
                },
                flags,
            );
        }
        for se in &snap.ambient_se {
            let idx = se.channel as usize;
            if idx < MAX_SE_CHANNELS {
                let ch = &mut self.se_channels[idx];
                ch.playing = true;
                ch.asset_raw = se.asset_raw.clone();
                ch.volume = se.volume;
                ch.looped = se.looped;
                self.push_op(
                    AudioOp::PlaySe {
                        channel: se.channel,
                        asset_raw: se.asset_raw.clone(),
                        volume: se.volume,
                        looped: se.looped,
                        fade_in_ms: 0,
                    },
                    flags,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_snapshot_and_ops() {
        let mut audio = AudioState::new();
        let mut flags = DirtyFlags::NONE;

        audio.play_bgm(b"BGM0013.ogg".to_vec(), &mut flags);
        audio.play_se(3, b"SE_RAIN.ogg".to_vec(), Some(true), &mut flags);
        audio.play_se(4, b"SE_CLICK.ogg".to_vec(), Some(false), &mut flags);
        assert!(flags.contains(DirtyFlags::AUDIO));
        let ops = audio.take_ops();
        assert_eq!(ops.len(), 3);

        let snap = audio.capture_snapshot();
        assert_eq!(snap.bgm.as_ref().unwrap().asset_raw, b"BGM0013.ogg");
        // 仅循环环境 SE 进入快照，一次性点击音效不进入快照
        assert_eq!(snap.ambient_se.len(), 1);
        assert_eq!(snap.ambient_se[0].channel, 3);

        audio.stop_bgm(&mut flags);
        let _ = audio.take_ops();
        audio.snap_from_snapshot(&snap, &mut flags);
        let restore_ops = audio.take_ops();
        assert!(matches!(restore_ops[0], AudioOp::StopAll));
        assert!(matches!(restore_ops[1], AudioOp::PlayBgm { .. }));
        assert!(matches!(restore_ops[2], AudioOp::PlaySe { channel: 3, .. }));
    }
}
