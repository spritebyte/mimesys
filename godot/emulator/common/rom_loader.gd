class_name RomLoader

const ARCADE_DB_PATH := "user://arcade_games.json"
const BIOS_DIR := "user://BIOS"
const HISCORE_DAT_PATH := "user://hiscore.dat"
## Not ROMs. (".md" is a Genesis ROM, so only README files with it are skipped.)
const SKIP_EXT := ["txt", "nfo", "htm", "html", "jpg", "png", "pdf"]
## Disc images (Sega CD): read from disk by the core, not loaded here. Zipped discs aren't
## supported: unzip them first.
const DISC_EXT := ["cue", "iso", "gdi", "chd", "cdi", "gcm", "rvz", "wia", "gcz", "ciso"]

# Loading a game is three steps (main.gd's execute_load does them in order):
#   1. read_rom(path, inner)       the bytes (from a file, or a zip), or "this is an arcade set"
#   2. guess_system(data, path)    which system: the Rust detector looks at the data first
#                                  (headers, code fingerprints), the extension/folder last
#   3. create_system(id, ...)      the EmuSystem for that system, with its BIOS if it has one
# When the guess isn't clear, main.gd asks the user (SystemPickDialog) between 2 and 3.


## Returns one of
##   {"kind": "cart", "data": PackedByteArray, "name": save-file name, "file": file name}
##   {"kind": "arcade"}            multi-file zip: load it with load_arcade(path)
##   {}                            couldn't read it
## file_inside_zip: a specific file from a zip (from the library or the zip picker).
static func read_rom(path: String, file_inside_zip: String = "") -> Dictionary:
	if path.get_extension().to_lower() in DISC_EXT:
		# discs are too big to pass as bytes: the core gets the path and reads sectors itself
		if not FileAccess.file_exists(path):
			return {}
		var blob := PackedByteArray("MCDP".to_ascii_buffer())
		blob.append_array(ProjectSettings.globalize_path(path).to_utf8_buffer())
		return _cart(blob, path.get_file())
	if path.get_extension().to_lower() != "zip":
		var data := FileAccess.get_file_as_bytes(path)
		if data.is_empty():
			return {}
		return _cart(data, path.get_file())

	var zip := ZIPReader.new()
	if zip.open(path) != OK:
		print("Error: can't open zip %s" % path.get_file())
		return {}
	var inner := file_inside_zip
	if inner == "":
		var roms: Array = []
		for f in zip.get_files():
			if f.ends_with("/") or f.begins_with("__MACOSX") or f.get_extension().to_lower() in SKIP_EXT or f.get_file().to_lower().begins_with("readme"):
				continue
			roms.append(f)
		if roms.size() > 1:
			zip.close()
			return {"kind": "arcade"}       # several ROMs = an arcade set, matched by the zip's name
		if roms.is_empty():
			zip.close()
			print("Error: zip file is empty: %s" % path.get_file())
			return {}
		inner = roms[0]
	var data := zip.read_file(inner)
	zip.close()
	print("Load file from zip: %s" % inner)
	return _cart(data, inner.get_file()) if not data.is_empty() else {}


static func _cart(data: PackedByteArray, file: String) -> Dictionary:
	return {"kind": "cart", "data": data, "file": file,
		"name": file.get_basename().to_lower().validate_filename()}

## The Rust detector's guesses, best first: {"clear": bool, "guesses": [{"system", "score", "why"}]}.
## `path` is the full path (folder names are a hint) with the file name at the end.
static func guess_system(data: PackedByteArray, path: String) -> Dictionary:
	var lines: PackedStringArray = EmuSystem.detect_rom(data, path)
	var guesses: Array = []
	for i in range(1, lines.size()):
		var parts := lines[i].split("|", true, 2)
		guesses.append({"system": parts[0], "score": int(parts[1]), "why": parts[2]})
	return {"clear": lines.size() > 0 and lines[0] == "clear", "guesses": guesses}


## Build the system. `system_id`: nes gb gbc gba sms gg md mcd 32x coleco pce a2600 a7800 a5200 lynx snes
static func create_system(system_id: String, data: PackedByteArray, name: String) -> Variant:
	var bios := PackedByteArray()
	match system_id:
		"nes":
			# a Famicom Disk System disk needs the FDS BIOS
			var fds := data.size() > 16 and ((data[0] == 0x46 and data[1] == 0x44 and data[2] == 0x53 and data[3] == 0x1A) \
				or data.slice(1, 15).get_string_from_ascii() == "*NINTENDO-HVC*")
			if fds:
				bios = load_bios(AppSettings.bios_path("nes", "user://BIOS/disksys.rom"))
				if bios.is_empty():
					OS.alert("Famicom Disk System games need the FDS BIOS: put disksys.rom (8 KB) in user://BIOS/, or pick it in System Options > NES.")
					return null
		"coleco":
			bios = load_bios(AppSettings.bios_path("coleco", "user://BIOS/colecovision.rom"))
			if bios.is_empty():
				print("Warning: no ColecoVision BIOS; most games won't start.")
		"gb", "gbc":
			bios = gb_boot_blob()
		"jaguar":
			bios = jaguar_bios()
			if bios.is_empty() and data.size() != 0x20000:
				OS.alert("Atari Jaguar needs its BIOS: put a 128 KB Boot ROM (e.g. jagboot.rom) in the BIOS folder.")
				return null
		"md":
			bios = md_options_blob()
		"mcd":
			bios = mcd_bios_blob()
		"32x":
			bios = m32x_bios_blob()
		"dc":
			bios = dc_bios_blob()
			if bios.size() <= 4:
				OS.alert("Dreamcast needs its BIOS: put dc_boot.bin (2 MB) and dc_flash.bin (128 KB) in the BIOS folder.")
				return null
		"ps1":
			bios = ps1_bios()
			# the BIOS file itself starts the console with no disc
			if bios.is_empty() and data.size() != 0x80000:
				OS.alert("PlayStation needs its BIOS: put a 512 KB BIOS (e.g. scph1001.bin) in the BIOS folder.")
				return null
		"ps2":
			bios = ps2_bios()
			# the BIOS file itself starts the console with no disc
			if bios.is_empty() and data.size() != 0x400000:
				OS.alert("PlayStation 2 needs its BIOS: put a 4 MB BIOS dump (e.g. scph39001.bin) or OpenPS2BIOS in the BIOS folder.")
				return null
		"3do":
			bios = threedo_bios()
			# the BIOS file itself starts the console with no disc
			if bios.is_empty() and data.size() != 0x100000:
				OS.alert("3DO needs its BIOS: put a 1 MB BIOS dump (e.g. panafz1.bin) in the BIOS folder.")
				return null
		"saturn":
			bios = saturn_bios()
			# the BIOS file itself starts the console with no disc
			if bios.is_empty() and data.size() != 0x80000:
				OS.alert("Saturn needs its BIOS: put a 512 KB Saturn BIOS (e.g. sega_101.bin or mpr-17933.bin) in the BIOS folder.")
				return null
		"gc":
			# optional: the IPL only adds its fonts (the boot is done without it)
			bios = gc_ipl()
		"nds":
			bios = nds_bios_blob()
		"a5200":
			# optional: without a real 5200 BIOS the core uses its bundled AltirraOS
			var path := AppSettings.bios_path("a5200", "user://BIOS/5200.rom")
			if FileAccess.file_exists(path):
				bios = load_bios(path)
		"lynx":
			# optional: without lynxboot.img the core does the boot ROM's job itself
			var lpath := AppSettings.bios_path("lynx", "user://BIOS/lynxboot.img")
			if FileAccess.file_exists(lpath):
				bios = load_bios(lpath)
		"snes":
			# coprocessor firmware (DSP-1 etc.); the core picks what the cartridge needs
			bios = snes_firmware_blob()
		"gba":
			bios = load_bios(AppSettings.bios_path("gba", "user://BIOS/gba_bios.bin"))
			if bios.is_empty():
				print("Warning: no GBA BIOS; starting the cartridge directly (BIOS calls won't work).")
	var sys := EmuSystem.new()
	if not sys.load_cartridge(system_id, data, name, bios):
		return null
	return sys


## SNES coprocessor firmware for the core: "SNFW", then for each file found in
## user://BIOS/ a name length byte, the file name, a u32 little-endian length and the data.
const SNES_FIRMWARE := ["dsp1", "dsp1b", "dsp2", "dsp3", "dsp4", "cx4"]

static func snes_firmware_blob() -> PackedByteArray:
	var out := PackedByteArray("SNFW".to_ascii_buffer())
	for fw in SNES_FIRMWARE:
		for suffix in [".rom", ".program.rom", ".data.rom"]:
			var file: String = fw + suffix
			var path := "user://BIOS/" + file
			if FileAccess.file_exists(path):
				var data := load_bios(path)
				out.append(file.length())
				out.append_array(file.to_ascii_buffer())
				var n := data.size()
				out.append_array(PackedByteArray([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, (n >> 24) & 0xFF]))
				out.append_array(data)
	return out


## Sega CD BIOS files for the core: "MCDB", then every 128 KB file in user://BIOS/ whose
## name looks like a Sega CD / Mega-CD BIOS (bios_CD_U.bin, segacd*.bin, Mega-CD*.bin ...),
## as name length byte, name, u32 little-endian length, data. The core picks by region.
static func mcd_bios_blob() -> PackedByteArray:
	var out := PackedByteArray("MCDB".to_ascii_buffer())
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return out
	for file in dir.get_files():
		var low := file.to_lower()
		var named := low.begins_with("bios_cd") or "segacd" in low or "sega cd" in low or "megacd" in low or "mega-cd" in low or "mega cd" in low
		if not named or not (low.get_extension() in ["bin", "md", "rom"]):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() != 0x20000:
			print("Sega CD: skipping %s (%d bytes, a BIOS is 131072)" % [file, data.size()])
			continue
		var name_bytes := file.to_utf8_buffer()
		out.append(name_bytes.size())
		out.append_array(name_bytes)
		var n := data.size()
		out.append_array(PackedByteArray([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, (n >> 24) & 0xFF]))
		out.append_array(data)
	return out


## Game Boy start-up for the core: the model, whether to skip the boot animation, and both
## boot ROMs (each optional; the core has open-source stand-ins). Format: "GBBC", then
## entries of a 4-byte tag, a u32 little-endian length and the data.
static func gb_boot_blob() -> PackedByteArray:
	var out := PackedByteArray("GBBC".to_ascii_buffer())
	var model: String = AppSettings.get_option("gb", "gb_model")
	var model_byte: int = {"dmg": 1, "cgb": 2, "sgb": 3}.get(model, 0)
	_gb_entry(out, "MODL", PackedByteArray([model_byte]))
	_gb_entry(out, "SKIP", PackedByteArray([1 if AppSettings.get_option("gb", "skip_bios") else 0]))
	var dmg_path: String = AppSettings.get_option("gb", "bios_dmg")
	if dmg_path == "":
		dmg_path = AppSettings.GB_DMG_BIOS_DEFAULT
	var cgb_path: String = AppSettings.get_option("gb", "bios")
	if cgb_path == "":
		cgb_path = AppSettings.BIOS_DEFAULTS["gb"]
	var sgb_path: String = AppSettings.get_option("gb", "bios_sgb")
	if sgb_path == "":
		sgb_path = AppSettings.GB_SGB_BIOS_DEFAULT
	for pair in [["DMG0", dmg_path], ["CGB0", cgb_path], ["SGB0", sgb_path]]:
		if FileAccess.file_exists(pair[1]):
			_gb_entry(out, pair[0], load_bios(pair[1]))
		else:
			print("Game Boy: no boot ROM at '%s', using the open-source one" % pair[1])
	return out


static func _gb_entry(out: PackedByteArray, tag: String, data: PackedByteArray) -> void:
	out.append_array(tag.to_ascii_buffer())
	var n := data.size()
	out.append_array(PackedByteArray([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, (n >> 24) & 0xFF]))
	out.append_array(data)


## Genesis load options for the core: "MDOP", region (0 auto, 1 USA, 2 Japan, 3 Europe),
## pad (0 = 6 buttons, 1 = 3 buttons).
static func md_options_blob() -> PackedByteArray:
	var region: int = {"usa": 1, "japan": 2, "europe": 3}.get(AppSettings.get_option("md", "md_region"), 0)
	var pad: int = 1 if AppSettings.get_option("md", "md_pad") == "3" else 0
	var out := PackedByteArray("MDOP".to_ascii_buffer())
	out.append(region)
	out.append(pad)
	return out


## 32X: "MARB", then name length byte, name, u32 little-endian length, data for every
## file in user://BIOS/ with "32x" in its name and a BIOS size (256 bytes 68000, 2 KB
## master SH-2, 1 KB slave SH-2: 32X_G_BIOS.BIN, 32X_M_BIOS.BIN, 32X_S_BIOS.BIN), plus
## "mdop" = the Genesis load options.
static func m32x_bios_blob() -> PackedByteArray:
	var out := PackedByteArray("MARB".to_ascii_buffer())
	var entries: Array = [["mdop", md_options_blob()]]
	var dir := DirAccess.open(BIOS_DIR)
	if dir != null:
		for file in dir.get_files():
			if not ("32x" in file.to_lower()):
				continue
			var data := load_bios(BIOS_DIR.path_join(file))
			if data.size() in [256, 1024, 2048]:
				entries.append([file, data])
	for e in entries:
		var name_bytes: PackedByteArray = e[0].to_utf8_buffer()
		var data: PackedByteArray = e[1]
		out.append(name_bytes.size())
		out.append_array(name_bytes)
		var n := data.size()
		out.append_array(PackedByteArray([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, (n >> 24) & 0xFF]))
		out.append_array(data)
	return out


## DS BIOS / firmware dumps, all optional (the core has a free BIOS and makes a firmware):
## "NDSB", then entries of a 4-byte tag, a u32 little-endian length and the data.
static func nds_bios_blob() -> PackedByteArray:
	var out := PackedByteArray("NDSB".to_ascii_buffer())
	for pair in [["B9", "bios9.bin"], ["B7", "bios7.bin"], ["FW", "firmware.bin"]]:
		var path: String = BIOS_DIR + "/" + pair[1]
		if not FileAccess.file_exists(path):
			continue
		var data := FileAccess.get_file_as_bytes(path)
		var tag := PackedByteArray([pair[0].unicode_at(0), pair[0].unicode_at(1), 0, 0])
		out.append_array(tag)
		var n := data.size()
		out.append_array(PackedByteArray([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, (n >> 24) & 0xFF]))
		out.append_array(data)
		print("DS: using %s" % path)
	return out


## Dreamcast BIOS files for the core: "DCBB", then entries of a 4-byte tag, a u32
## little-endian length and the data: BOOT = dc_boot.bin (2 MB), FLSH = dc_flash.bin
## (128 KB), CABL = the video cable (0 VGA, 2 RGB, 3 composite), BCST = broadcast override
## (0 NTSC, 1 PAL; left out for "as the flash says"). Returns just "DCBB" when
## the BIOS is missing.
## The PlayStation BIOS: System Options' choice, else the first 512 KB file in the BIOS
## folder named like one (scph*, *psx*, *ps1*).
static func ps1_bios() -> PackedByteArray:
	var chosen := AppSettings.bios_path("ps1", "")
	if chosen != "" and FileAccess.file_exists(chosen):
		return load_bios(chosen)
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return PackedByteArray()
	var files := dir.get_files()
	files.sort()
	for file in files:
		var low := file.to_lower()
		if not (low.begins_with("scph") or "psx" in low or "ps1" in low):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() == 0x80000:
			print("PlayStation BIOS: %s" % file)
			return data
	return PackedByteArray()


## The PlayStation 2 BIOS: System Options' choice, else the first 4 MB file in the BIOS
## folder named like one (scph*, *ps2*, which includes OpenPS2BIOS).
static func ps2_bios() -> PackedByteArray:
	var chosen := AppSettings.bios_path("ps2", "")
	if chosen != "" and FileAccess.file_exists(chosen):
		return load_bios(chosen)
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return PackedByteArray()
	var files := dir.get_files()
	files.sort()
	for file in files:
		var low := file.to_lower()
		if not (low.begins_with("scph") or "ps2" in low):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() == 0x400000:
			print("PlayStation 2 BIOS: %s" % file)
			return data
	return PackedByteArray()

## The GameCube IPL (optional): System Options' choice, else the first 2 MB file in the
## BIOS folder named like one (ipl*, *gc*, *gamecube*).
static func gc_ipl() -> PackedByteArray:
	var chosen := AppSettings.bios_path("gc", "")
	if chosen != "" and FileAccess.file_exists(chosen):
		return load_bios(chosen)
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return PackedByteArray()
	var files := dir.get_files()
	files.sort()
	for file in files:
		var low := file.to_lower()
		if not (low.begins_with("ipl") or "gc" in low or "gamecube" in low):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() == 0x200000:
			print("GameCube IPL: %s" % file)
			return data
	return PackedByteArray()

static func threedo_bios() -> PackedByteArray:
	var chosen := AppSettings.bios_path("3do", "")
	if chosen != "" and FileAccess.file_exists(chosen):
		return load_bios(chosen)
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return PackedByteArray()
	var files := dir.get_files()
	files.sort()
	for file in files:
		var low := file.to_lower()
		if not (low.begins_with("panafz") or "3do" in low):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() == 0x100000:
			print("3DO BIOS: %s" % file)
			return data
	return PackedByteArray()

static func jaguar_bios() -> PackedByteArray:
	var chosen := AppSettings.bios_path("jaguar", "")
	if chosen != "" and FileAccess.file_exists(chosen):
		return load_bios(chosen)
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return PackedByteArray()
	var files := dir.get_files()
	files.sort()
	for file in files:
		var low := file.to_lower()
		if not ("jag" in low):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() == 0x20000:
			print("Atari Jaguar BIOS: %s" % file)
			return data
	return PackedByteArray()

## The Saturn BIOS: System Options' choice, else the first 512 KB file in the BIOS folder
## named like one (sega_1*, sega1*, mpr-1793*, mpr-1694*, *saturn*).
static func saturn_bios() -> PackedByteArray:
	var chosen := AppSettings.bios_path("saturn", "")
	if chosen != "" and FileAccess.file_exists(chosen):
		return load_bios(chosen)
	var dir := DirAccess.open(BIOS_DIR)
	if dir == null:
		return PackedByteArray()
	var files := dir.get_files()
	files.sort()
	for file in files:
		var low := file.to_lower()
		if not (low.begins_with("sega_1") or low.begins_with("sega1") or low.begins_with("mpr-1793") or low.begins_with("mpr-1694") or "saturn" in low):
			continue
		var data := load_bios(BIOS_DIR.path_join(file))
		if data.size() == 0x80000:
			print("Saturn BIOS: %s" % file)
			return data
	return PackedByteArray()


static func dc_bios_blob() -> PackedByteArray:
	var out := PackedByteArray("DCBB".to_ascii_buffer())
	var boot := ""
	for name in ["dc_boot.bin", "dc_bios.bin", "dc/dc_boot.bin"]:
		if FileAccess.file_exists(BIOS_DIR.path_join(name)):
			boot = BIOS_DIR.path_join(name)
			break
	if boot == "":
		print("Dreamcast: no dc_boot.bin in %s" % BIOS_DIR)
		return out
	_gb_entry(out, "BOOT", load_bios(boot))
	for name in ["dc_flash.bin", "dc_nvmem.bin", "dc/dc_flash.bin"]:
		if FileAccess.file_exists(BIOS_DIR.path_join(name)):
			_gb_entry(out, "FLSH", load_bios(BIOS_DIR.path_join(name)))
			break
	var cable: int = {"vga": 0, "rgb": 2}.get(AppSettings.get_option("dc", "dc_cable"), 3)
	_gb_entry(out, "CABL", PackedByteArray([cable]))
	var bc = {"ntsc": 0, "pal": 1}.get(AppSettings.get_option("dc", "dc_broadcast"), -1)
	if bc >= 0:
		_gb_entry(out, "BCST", PackedByteArray([bc]))
	return out


## The controls/options profile for a system id (Game Boy Color shares the Game Boy's).
static func profile_id(system_id: String) -> String:
	match system_id:
		"gbc": return "gb"
		"mcd": return "md"      # same pad
		"32x": return "md"
	return system_id


static func load_bios(p_path: String) -> PackedByteArray:
	if p_path == "" or not FileAccess.file_exists(p_path):
		print("Warning: BIOS not found at '%s'" % p_path)
		return PackedByteArray()
	var file := FileAccess.open(p_path, FileAccess.READ)
	var data := file.get_buffer(file.get_length())
	file.close()
	return data

static func load_arcade(zip_path: String) -> EmuSystem:
	var found := resolve_arcade(zip_path, _load_arcade_db())
	if found.is_empty():
		return null
	# MAME's hiscore.dat (user:// or the BIOS folder): the core picks this set's entry
	# and saves the score table for boards without battery RAM
	for p in [HISCORE_DAT_PATH, BIOS_DIR.path_join("hiscore.dat")]:
		if FileAccess.file_exists(p):
			found["regions"]["hiscore.dat"] = FileAccess.get_file_as_bytes(p)
			break
	var sys := EmuSystem.new()
	if not sys.load_arcade(found["driver"], found["set_id"], found["regions"]):
		return null
	return sys


## Returns {"set_id", "driver", "title", "regions": {name: PackedByteArray}}, or {} on failure.
static func resolve_arcade(zip_path: String, db: Dictionary) -> Dictionary:
	var folder := zip_path.get_base_dir()
	var zip_id := zip_path.get_file().get_basename().to_lower()
	var cache := {}   # zip id -> index, so each zip is only read and hashed once
	var own := _zip_index(cache, folder, zip_id)
	if own.is_empty():
		push_error("Can't open %s" % zip_path)
		return {}

	var candidates: Array = []
	if db.has(zip_id):
		candidates.append(zip_id)
	# A zip named after a known set only falls back to sets of the same family (its
	# parent and clones). Without this, a set with one ROM missing could quietly load a
	# different game that happens to share a few chips (Double Dragon II -> Double Dragon).
	var family := _root_of(db, zip_id) if db.has(zip_id) else ""
	for set_id in _sets_by_overlap(db, own):
		if set_id != zip_id and (family == "" or _root_of(db, set_id) == family):
			candidates.append(set_id)
	if candidates.is_empty():
		push_error("%s doesn't match any arcade set in the database" % zip_path.get_file())
		return {}

	var first_missing: Array = []
	for set_id in candidates:
		var pool: Array = [own]
		# parents' zips, then device zips (MAME keeps chip ROMs like the Votrax's
		# sc01a.bin in their own zip, e.g. votrsc01a.zip)
		for id in [set_id] + _parents_of(db, set_id) + _devices_of(db, set_id):
			if id == zip_id:
				continue
			var idx := _zip_index(cache, folder, id)
			if not idx.is_empty():
				pool.append(idx)
		# last resort: the BIOS folder, for chip ROMs shared by several games (sc01a.bin)
		var bios := _bios_index(cache)
		if not bios.is_empty():
			pool.append(bios)
		var built := _build_regions(db, set_id, pool)
		if built["missing"].is_empty():
			if set_id != zip_id:
				print("%s identified as '%s' by its contents" % [zip_path.get_file(), set_id])
			print("\n--- [ Arcade: %s ] ---" % db[set_id].get("title", set_id))
			return {
				"set_id": set_id,
				"driver": _driver_of(db, set_id),
				"title": db[set_id].get("title", set_id),
				"regions": built["regions"],
			}
		if first_missing.is_empty():
			first_missing = built["missing"].map(func(m): return "%s: %s" % [set_id, m])

	push_error("%s: missing ROMs\n  %s" % [zip_path.get_file(), "\n  ".join(first_missing)])
	return {}


## Reads and hashes every file in <folder>/<id>.zip. Returns {} if there's no such zip.
static func _zip_index(cache: Dictionary, folder: String, id: String) -> Dictionary:
	if cache.has(id):
		return cache[id]
	var idx := {}
	var zip := ZIPReader.new()
	if zip.open(folder.path_join(id + ".zip")) == OK:
		idx = {"by_sha1": {}, "by_name": {}}
		for f in zip.get_files():
			if f.ends_with("/"):
				continue
			var data := zip.read_file(f)
			if data.is_empty():
				continue
			idx["by_name"][f.get_file().to_lower()] = data
			idx["by_sha1"][_sha1(data)] = data
		zip.close()
	cache[id] = idx
	return idx


## Loose files and the contents of zips in the BIOS folder (user://BIOS), by SHA-1 and name.
static func _bios_index(cache: Dictionary) -> Dictionary:
	const KEY := "<bios>"
	if cache.has(KEY):
		return cache[KEY]
	var idx := {}
	var dir := DirAccess.open(BIOS_DIR)
	if dir != null:
		idx = {"by_sha1": {}, "by_name": {}}
		for f in dir.get_files():
			var path := BIOS_DIR.path_join(f)
			if f.get_extension().to_lower() == "zip":
				var zip := ZIPReader.new()
				if zip.open(path) == OK:
					for inner in zip.get_files():
						if inner.ends_with("/"):
							continue
						var data := zip.read_file(inner)
						if not data.is_empty():
							idx["by_name"][inner.get_file().to_lower()] = data
							idx["by_sha1"][_sha1(data)] = data
					zip.close()
			else:
				var file := FileAccess.open(path, FileAccess.READ)
				if file == null or file.get_length() > 1024 * 1024:   # skip anything big
					continue
				var data := file.get_buffer(file.get_length())
				file.close()
				if not data.is_empty():
					idx["by_name"][f.to_lower()] = data
					idx["by_sha1"][_sha1(data)] = data
	cache[KEY] = idx
	return idx


static func _sha1(data: PackedByteArray) -> String:
	var ctx := HashingContext.new()
	ctx.start(HashingContext.HASH_SHA1)
	ctx.update(data)
	return ctx.finish().hex_encode()


## Every set that shares at least one ROM with this zip, most shared first.
static func _sets_by_overlap(db: Dictionary, idx: Dictionary) -> Array:
	var scored: Array = []
	for set_id in db:
		var hits := 0
		for region in _resolve_regions(db, set_id).values():
			for rom in region["roms"]:
				if idx["by_sha1"].has(rom.get("sha1", "")):
					hits += 1
		if hits > 0:
			scored.append([hits, set_id])
	scored.sort_custom(func(a, b): return a[0] > b[0])
	return scored.map(func(s): return s[1])


## The top parent of a set (the set itself if it has none).
static func _root_of(db: Dictionary, set_id: String) -> String:
	var parents := _parents_of(db, set_id)
	return parents[-1] if not parents.is_empty() else set_id


static func _parents_of(db: Dictionary, set_id: String) -> Array:
	var out: Array = []
	var id: String = db.get(set_id, {}).get("parent", "")
	while id != "" and not out.has(id):
		out.append(id)
		id = db.get(id, {}).get("parent", "")
	return out


static func _find_rom(pool: Array, rom: Dictionary) -> PackedByteArray:
	var sha: String = rom.get("sha1", "")
	for idx in pool:
		if sha != "":
			if idx["by_sha1"].has(sha):
				return idx["by_sha1"][sha]
		elif idx["by_name"].has(rom["name"].to_lower()):
			return idx["by_name"][rom["name"].to_lower()]
	return PackedByteArray()


## Returns {"regions": {...}, "missing": [descriptions]}
static func _build_regions(db: Dictionary, set_id: String, pool: Array) -> Dictionary:
	var out := {}
	var missing: Array = []
	var regions := _resolve_regions(db, set_id)
	for region_name in regions:
		var region: Dictionary = regions[region_name]
		# "optional": true = the game runs without it (e.g. a speech chip ROM)
		var optional: bool = region.get("optional", false)
		var found_any := false
		var buf := PackedByteArray()
		buf.resize(region["size"].hex_to_int())   # zero-filled
		# "fill": "0xff" = MAME's ROMREGION_ERASEFF (gaps between ROMs read as FF)
		if region.has("fill"):
			buf.fill(region["fill"].hex_to_int())
		for rom in region["roms"]:
			var data := _find_rom(pool, rom)
			if data.is_empty():
				if optional:
					print("Optional ROM not found: %s (region %s)" % [rom["name"], region_name])
				else:
					missing.append("%s (sha1 %s)" % [rom["name"], rom.get("sha1", "?")])
				continue
			found_any = true
			var file_off: int = rom.get("file_offset", "0x0").hex_to_int()
			var size: int = rom["size"].hex_to_int()
			if data.size() < file_off + size:
				missing.append("%s is too small (%d bytes)" % [rom["name"], data.size()])
				continue
			var chunk := data.slice(file_off, file_off + size)
			var nibble: String = rom.get("nibble", "")
			# "step": 2 = every other byte (MAME ROM_LOAD16_BYTE)
			var step: int = rom.get("step", "0x1").hex_to_int()
			# "group": 2 = 16-bit words, `step` apart (MAME ROM_LOAD64_WORD: group 2, step 8)
			# "swap": true = bytes of each word swapped (MAME ROM_LOAD16_WORD_SWAP)
			var group: int = int(rom.get("group", 1))
			var swap: bool = rom.get("swap", false)
			for off in [rom["offset"]] + rom.get("reload", []):
				if nibble == "":
					# done in Rust: a byte loop here is slow for multi-megabyte ROMs
					buf = EmuSystem.place_rom(buf, off.hex_to_int(), chunk, step, group, swap)
				else:
					_copy_into(buf, off.hex_to_int(), chunk, nibble, step)
		if optional and not found_any:
			continue
		out[region_name] = buf
	return {"regions": out, "missing": missing}


# A variant's regions replace its parent's, one whole region at a time
static func _resolve_regions(db: Dictionary, set_id: String) -> Dictionary:
	var game: Dictionary = db[set_id]
	var regions := {}
	if game.has("parent") and db.has(game["parent"]):
		regions = _resolve_regions(db, game["parent"])
	regions.merge(game.get("regions", {}), true)
	return regions


## Device zips a set can take ROMs from ("devices": ["votrsc01a"]), inherited from parents.
static func _devices_of(db: Dictionary, set_id: String) -> Array:
	var out: Array = []
	for id in [set_id] + _parents_of(db, set_id):
		for d in db.get(id, {}).get("devices", []):
			if not out.has(d):
				out.append(d)
	return out


# Variants inherit "driver" from the parent if they don't set it
static func _driver_of(db: Dictionary, set_id: String) -> String:
	var game: Dictionary = db[set_id]
	if game.has("driver"):
		return game["driver"]
	return _driver_of(db, game["parent"])


# nibble: "" = overwrite, "low" = OR into bits 0-3, "high" = OR into bits 4-7
# step: distance between destination bytes (2 for MAME ROM_LOAD16_BYTE)
static func _copy_into(dst: PackedByteArray, offset: int, src: PackedByteArray, nibble: String = "", step: int = 1) -> void:
	for i in src.size():
		var d := offset + i * step
		match nibble:
			"low":  dst[d] |= src[i] & 0x0F
			"high": dst[d] |= (src[i] & 0x0F) << 4
			_:      dst[d] = src[i]


static func _load_arcade_db() -> Dictionary:
	if not FileAccess.file_exists(ARCADE_DB_PATH):
		return {}
	var parsed = JSON.parse_string(FileAccess.get_file_as_string(ARCADE_DB_PATH))
	return parsed if parsed is Dictionary else {}
