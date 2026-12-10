extends Control
class_name ChoiceModal

## 分支选项模态层（预建 8 个高 >=64px 固定按钮槽位，期间彻底拦截底层舞台点击）。

signal choice_selected(index: int)

const MAX_CHOICE_SLOTS := 8

var _buttons: Array[Button] = []
var _indices: Array[int] = []


func _ready() -> void:
	set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	mouse_filter = Control.MOUSE_FILTER_STOP
	visible = false

	var dim := ColorRect.new()
	dim.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	dim.color = Color(0.0, 0.0, 0.0, 0.48)
	dim.mouse_filter = Control.MOUSE_FILTER_STOP
	add_child(dim)

	var center := CenterContainer.new()
	center.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	center.mouse_filter = Control.MOUSE_FILTER_IGNORE
	add_child(center)

	var vbox := VBoxContainer.new()
	vbox.add_theme_constant_override("separation", 16)
	vbox.alignment = BoxContainer.ALIGNMENT_CENTER
	center.add_child(vbox)

	_buttons.resize(MAX_CHOICE_SLOTS)
	_indices.resize(MAX_CHOICE_SLOTS)
	for i in range(MAX_CHOICE_SLOTS):
		var btn := Button.new()
		btn.name = "ChoiceBtn_%d" % i
		UiStyle.style_button(btn, 28, Vector2(720, 68))
		btn.visible = false
		btn.pressed.connect(_on_slot_pressed.bind(i))
		vbox.add_child(btn)
		_buttons[i] = btn
		_indices[i] = i


func apply_choices(choices: Array) -> void:
	if choices.is_empty():
		visible = false
		for b in _buttons:
			b.visible = false
			b.release_focus()
		return

	visible = true
	var count := mini(choices.size(), MAX_CHOICE_SLOTS)
	for i in range(MAX_CHOICE_SLOTS):
		var btn := _buttons[i]
		if i < count:
			var item: Dictionary = choices[i]
			_indices[i] = int(item.get("index", i))
			btn.text = str(item.get("text", "选项 %d" % (i + 1)))
			btn.disabled = not bool(item.get("enabled", true))
			btn.visible = true
		else:
			btn.visible = false
			btn.release_focus()


func get_choice_button(slot_idx: int) -> Button:
	if slot_idx >= 0 and slot_idx < _buttons.size():
		return _buttons[slot_idx]
	return null


func _on_slot_pressed(slot_idx: int) -> void:
	if slot_idx < 0 or slot_idx >= _indices.size():
		return
	var target_idx := _indices[slot_idx]
	_buttons[slot_idx].release_focus()
	choice_selected.emit(target_idx)
