class_name MemoryCardDialog
extends AcceptDialog
## Emulation > Memory Cards (Dreamcast, PlayStation, PlayStation 2, GameCube). Each card is a file:
## - Dreamcast: user://GD_EMU/DC/VMU/<name>.bin, the raw 128 KB VMU image (option "dc_card").
## - PlayStation: user://GD_EMU/PS1/MemoryCards/<name>.mcd (also .mcr / .bin / .mem: the
##   raw 128 KB card image other emulators use), slot 1 (option "ps1_card").
## - PlayStation 2: user://GD_EMU/PS2/MemoryCards/<name>.ps2, the raw 8 MB card with its
##   ECC bytes (8 650 752 bytes, PCSX2's .ps2 layout), slot 1 (option "ps2_card"). A new one
##   is blank: the PS2's browser (or a game) formats it.
## - GameCube: user://GD_EMU/GC/MemoryCards/<name>.raw, Dolphin's raw card image (59 to 2043
##   blocks: 512 KB to 16 MB; a new one is 2 MB, 251 blocks, formatted when it first goes in).
##   Two slots, A and B (options "gc_card_a" / "gc_card_b"); B starts empty.
## A dump dropped in the folder shows up. Swapping while a game runs pulls the old card out
## for a moment, as on the console.
##
## main.gd: game_loaded(...) after a game starts, save_if_dirty() on the save timer,
## game_stopped() before power off, open_dialog() from the menu.

## per system: folder, option, new-card extension, extensions listed, name, card size and
## how a new card starts (byte value)
const SYSTEMS := {
	"dc": {"root": "user://GD_EMU/DC/VMU", "option": "dc_card", "ext": "bin", "exts": ["bin"],
		"name": "Dreamcast", "slot": "controller 1's slot", "size": 131072, "blank": 0},
	"ps1": {"root": "user://GD_EMU/PS1/MemoryCards", "option": "ps1_card", "ext": "mcd",
		"exts": ["mcd", "mcr", "bin", "mem"], "name": "PlayStation", "slot": "slot 1", "size": 131072, "blank": 0},
	"ps2": {"root": "user://GD_EMU/PS2/MemoryCards", "option": "ps2_card", "ext": "ps2",
		"exts": ["ps2"], "name": "PlayStation 2", "slot": "slot 1", "size": 8650752, "blank": 255},
	"gc": {"root": "user://GD_EMU/GC/MemoryCards", "options": ["gc_card_a", "gc_card_b"], "ext": "raw",
		"exts": ["raw"], "name": "GameCube", "slots": ["slot A", "slot B"], "size": 2097152, "blank": 0,
		"sizes": [524288, 1048576, 2097152, 4194304, 8388608, 16777216]},
}


var _emu: Variant = null           # the EmuSystem, while a game with cards runs
var _mutex: Mutex = null
var _system := "dc"                # whose cards the dialog shows
var _slot_i := 0                   # which slot (GameCube: 0 = A, 1 = B)
var _slot_pick := OptionButton.new()
var _take_out := Button.new()
var _names: PackedStringArray = []
var _files := {}                   # card name -> file name
var _which := OptionButton.new()

var _slot := Label.new()
var _list := ItemList.new()
var _status := Label.new()
var _new_name := LineEdit.new()
var _insert := Button.new()
var _delete := Button.new()
var _confirm := ConfirmationDialog.new()


func _card_size() -> int:
	return SYSTEMS[_system]["size"]


## Is `n` bytes a card of this system?
func _size_ok(n: int) -> bool:
	return n in SYSTEMS[_system].get("sizes", [_card_size()])


func _size_text() -> String:
	if _system == "gc":
		return "GameCube (.raw, 512 KB to 16 MB)"
	return "8 MB" if _card_size() > 1000000 else "128 KB"


## The slots' names ("slot 1"; GameCube "slot A", "slot B")
func _slots() -> Array:
	return SYSTEMS[_system].get("slots", [SYSTEMS[_system].get("slot", "slot 1")])


func _option(slot: int) -> String:
	if SYSTEMS[_system].has("options"):
		return SYSTEMS[_system]["options"][slot]
	return SYSTEMS[_system]["option"]


func _init() -> void:
	title = "Memory Cards"
	ok_button_text = "Done"
	min_size = Vector2i(640, 420)

	var box := VBoxContainer.new()
	box.add_theme_constant_override("separation", 10)
	for id in SYSTEMS:
		_which.add_item(SYSTEMS[id]["name"])
		_which.set_item_metadata(_which.item_count - 1, id)
	_which.item_selected.connect(func(i):
		_system = _which.get_item_metadata(i)
		_slot_i = 0
		_refresh())
	box.add_child(_which)
	_slot_pick.item_selected.connect(func(i):
		_slot_i = i
		_refresh())
	box.add_child(_slot_pick)
	box.add_child(_slot)

	_list.size_flags_vertical = Control.SIZE_EXPAND_FILL
	_list.custom_minimum_size.y = 220
	_list.item_selected.connect(func(_i): _update_buttons())
	_list.item_activated.connect(func(_i): _put_in_slot())
	box.add_child(_list)

	var row := HBoxContainer.new()
	_insert.text = "Put in slot"
	_insert.pressed.connect(_put_in_slot)
	row.add_child(_insert)
	_take_out.text = "Take out"
	_take_out.tooltip_text = "Leave the slot empty"
	_take_out.pressed.connect(_take_out_card)
	row.add_child(_take_out)
	_delete.text = "Delete…"
	_delete.pressed.connect(func():
		var n := _selected()
		if n == "":
			return
		_confirm.dialog_text = "Delete memory card \"%s\" and every save on it?" % n
		_confirm.popup_centered())
	row.add_child(_delete)
	var folder := Button.new()
	folder.text = "Open folder"
	folder.tooltip_text = "Card files are raw card images: copy one in to use it"
	folder.pressed.connect(func():
		DirAccess.make_dir_recursive_absolute(_root())
		OS.shell_open(ProjectSettings.globalize_path(_root())))
	row.add_child(folder)
	box.add_child(row)

	var make := HBoxContainer.new()
	_new_name.placeholder_text = "New card name"
	_new_name.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	_new_name.text_submitted.connect(func(_t): _create())
	make.add_child(_new_name)
	var create := Button.new()
	create.text = "+ New blank card"
	create.pressed.connect(_create)
	make.add_child(create)
	box.add_child(make)

	_status.modulate = Color(1, 1, 1, 0.75)
	box.add_child(_status)
	add_child(box)

	_confirm.confirmed.connect(_delete_selected)
	add_child(_confirm)


func _root() -> String:
	return SYSTEMS[_system]["root"]


func _path(card: String) -> String:
	var f: String = _files.get(card, "%s.%s" % [card, SYSTEMS[_system]["ext"]])
	return "%s/%s" % [_root(), f]


func _list_files() -> void:
	_files = {}
	for f in DirAccess.get_files_at(_root()):
		if f.get_extension().to_lower() in SYSTEMS[_system]["exts"] and not _files.has(f.get_basename()):
			_files[f.get_basename()] = f


func _current(slot: int = -1) -> String:
	return str(AppSettings.get_option(_system, _option(_slot_i if slot < 0 else slot)))


## Is card `n` in any slot?
func _in_a_slot(n: String) -> bool:
	for k in _slots().size():
		if _current(k) == n:
			return true
	return false


func _selected() -> String:
	var sel := _list.get_selected_items()
	return _names[sel[0]] if sel.size() > 0 else ""


## Call after a game starts. A Dreamcast or PlayStation game gets the chosen card; the
## first time, the game's own card (a fresh one) becomes that card's file.
func game_loaded(emu: Variant, mutex: Mutex, system_id: String) -> void:
	_emu = null
	if not SYSTEMS.has(system_id):
		return
	_system = system_id
	_emu = emu
	_mutex = mutex
	DirAccess.make_dir_recursive_absolute(_root())
	_list_files()
	for slot in _slots().size():
		var cur := _current(slot)
		if cur == "":
			continue   # an empty slot
		var path := _path(cur)
		if FileAccess.file_exists(path):
			var data := FileAccess.get_file_as_bytes(path)
			_mutex.lock()
			var ok: bool = _emu.insert_memory_card_in(slot, data, false)
			_mutex.unlock()
			if ok and system_id == "gc":
				_write_current(slot)   # (a blank file is formatted as it goes in)
		else:
			if system_id != "dc":
				# a fresh card (the Dreamcast keeps the one from its save file)
				_mutex.lock()
				_emu.insert_memory_card_in(slot, PackedByteArray(), false)
				_mutex.unlock()
			_write_current(slot)


## Write the card in the slot to its file if the game changed it.
func save_if_dirty() -> void:
	if _emu == null:
		return
	for slot in _slots().size():
		_mutex.lock()
		var dirty: bool = _emu.memory_card_dirty_in(slot)
		_mutex.unlock()
		if dirty:
			_write_current(slot)


func game_stopped() -> void:
	save_if_dirty()
	_emu = null


func open_dialog() -> void:
	save_if_dirty()
	for i in _which.item_count:
		if _which.get_item_metadata(i) == _system:
			_which.select(i)
	_which.disabled = _emu != null      # a running game's cards only
	_refresh()
	popup_centered()


## The card in a slot (default: the one shown), from the running game, to its file.
func _write_current(slot: int = -1) -> void:
	if _emu == null:
		return
	if slot < 0:
		slot = _slot_i
	if _current(slot) == "":
		return
	_mutex.lock()
	var data: PackedByteArray = _emu.get_memory_card_in(slot)
	_mutex.unlock()
	if not _size_ok(data.size()):
		return
	var f := FileAccess.open(_path(_current(slot)), FileAccess.WRITE)
	if f:
		f.store_buffer(data)
		f.close()


func _refresh() -> void:
	DirAccess.make_dir_recursive_absolute(_root())
	_list_files()
	_names = PackedStringArray(_files.keys())
	_names.sort()
	var slots := _slots()
	_slot_pick.clear()
	for k in slots.size():
		var c := _current(k)
		_slot_pick.add_item("%s: %s" % [slots[k].capitalize(), c if c != "" else "(empty)"])
	_slot_pick.visible = slots.size() > 1
	_slot_i = mini(_slot_i, slots.size() - 1)
	_slot_pick.select(_slot_i)
	var cur := _current()
	var sysname: String = SYSTEMS[_system]["name"]
	_slot.text = "In %s: %s%s" % [slots[_slot_i], cur if cur != "" else "(empty)", "" if _emu else "   (used when a %s game starts)" % sysname]
	_list.clear()
	for n in _names:
		var info: PackedStringArray = EmuSystem.card_info(_system, FileAccess.get_file_as_bytes(_path(n)))
		var text := n
		if info.is_empty():
			text += "   (not a %s card image)" % _size_text()
		elif _system == "ps2":
			text += "   " + info[0]
		else:
			var saves := info.slice(1)
			text += "   %s blocks free" % info[0]
			if saves.size() > 0:
				text += "  ·  " + ", ".join(saves)
		if n == cur:
			text = "▶ " + text
		elif _in_a_slot(n):
			text = "◇ " + text + "   (in the other slot)"
		_list.add_item(text)
		if n == cur:
			_list.select(_list.item_count - 1)
	_update_buttons()


func _update_buttons() -> void:
	var n := _selected()
	_insert.disabled = n == "" or _in_a_slot(n)
	_delete.disabled = n == "" or _in_a_slot(n)
	# (only a GameCube's slots can be empty)
	_take_out.visible = _system == "gc"
	_take_out.disabled = _current() == ""


func _put_in_slot() -> void:
	var n := _selected()
	if n == "" or _in_a_slot(n):
		return
	var data := FileAccess.get_file_as_bytes(_path(n))
	if not _size_ok(data.size()):
		_status.text = "\"%s\" isn't a %s card image." % [n, _size_text()]
		return
	# the old card's latest contents first
	_write_current()
	AppSettings.set_option(_system, _option(_slot_i), n)
	AppSettings.save_settings()
	if _emu:
		_mutex.lock()
		var ok: bool = _emu.insert_memory_card_in(_slot_i, data, true)
		_mutex.unlock()
		if ok and _system == "gc":
			_write_current()   # (formatted if it was blank)
		_status.text = "Swapped in \"%s\"." % n if ok else "\"%s\" didn't go in." % n
	else:
		_status.text = "\"%s\" goes in %s when a %s game starts." % [n, _slots()[_slot_i], SYSTEMS[_system]["name"]]
	_refresh()


## GameCube: leave the slot empty
func _take_out_card() -> void:
	if _current() == "":
		return
	_write_current()
	AppSettings.set_option(_system, _option(_slot_i), "")
	AppSettings.save_settings()
	if _emu:
		_mutex.lock()
		_emu.remove_memory_card_in(_slot_i)
		_mutex.unlock()
	_status.text = "%s is empty." % _slots()[_slot_i].capitalize()
	_refresh()


func _create() -> void:
	var n := _new_name.text.strip_edges().validate_filename()
	if n == "":
		n = "Card %d" % (_names.size() + 1)
	if FileAccess.file_exists(_path(n)):
		_status.text = "There's already a card called \"%s\"." % n
		return
	DirAccess.make_dir_recursive_absolute(_root())
	var data := PackedByteArray()
	data.resize(_card_size())   # formatted the first time it's used
	if SYSTEMS[_system]["blank"] != 0:
		data.fill(SYSTEMS[_system]["blank"])   # PS2: erased flash
	var f := FileAccess.open(_path(n), FileAccess.WRITE)
	if f == null:
		_status.text = "Couldn't create \"%s\"." % n
		return
	f.store_buffer(data)
	f.close()
	_new_name.text = ""
	_status.text = "Made \"%s\". Select it and click Put in slot." % n
	_refresh()
	var i := _names.find(n)
	if i >= 0:
		_list.select(i)
		_update_buttons()


func _delete_selected() -> void:
	var n := _selected()
	if n == "" or _in_a_slot(n):
		return
	DirAccess.remove_absolute(_path(n))
	_status.text = "Deleted \"%s\"." % n
	_refresh()
