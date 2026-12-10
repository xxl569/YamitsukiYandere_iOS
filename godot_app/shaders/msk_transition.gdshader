shader_type canvas_item;
render_mode blend_mix, unshaded;

// 冻结的前帧画面（Straight Alpha，严禁预乘避免黑边）
uniform sampler2D prev_frame : source_color, filter_linear, repeat_disable;
// .mal 解码得到的 L8 单通道灰度梯度遮罩
uniform sampler2D mask_tex : filter_linear, repeat_disable;
// 过渡进度：0.0 = 完全显示旧帧，1.0 = 完全透明露出底层新画面
uniform float progress : hint_range(0.0, 1.0) = 0.0;
// 遮罩边缘羽化宽度，消除阶跃锯齿
uniform float feather : hint_range(0.001, 0.5) = 0.08;
// 过渡模式：0 = CrossFade，1 = MaskWipe，2 = ZoomFade
uniform int mode = 0;

void fragment() {
	float p = clamp(progress, 0.0, 1.0);
	vec2 sample_uv = UV;
	float out_alpha = 1.0;

	if (mode == 2) {
		// ZoomFade：前帧以画面中心微放大并平滑淡出
		float zoom = mix(1.0, 1.15, p);
		sample_uv = (UV - vec2(0.5)) / zoom + vec2(0.5);
		bool in_bounds = sample_uv.x >= 0.0 && sample_uv.x <= 1.0 && sample_uv.y >= 0.0 && sample_uv.y <= 1.0;
		out_alpha = in_bounds ? (1.0 - p) : 0.0;
	} else if (mode == 1) {
		// MaskWipe：将阈值扩展到 [-f, 1+f]，保证 p=0 全显旧帧、p=1 全透新帧且过渡平滑无锯齿
		float f = max(feather, 0.001);
		float threshold = mix(-f, 1.0 + f, p);
		float mask_val = texture(mask_tex, UV).r;
		out_alpha = smoothstep(threshold - f, threshold + f, mask_val);
	} else {
		// CrossFade：纯 Straight Alpha 线性交叉淡入淡出
		out_alpha = 1.0 - p;
	}

	vec4 prev_col = texture(prev_frame, clamp(sample_uv, vec2(0.0), vec2(1.0)));
	COLOR = vec4(prev_col.rgb, prev_col.a * clamp(out_alpha, 0.0, 1.0));
}
