#!/usr/bin/env python3
"""Neo Geo entries for files/arcade_games.json, from MAME's src/mame/snk/neogeo.cpp
(BSD-3-Clause).

    python3 tools/neogeo_json.py path/to/neogeo.cpp files/arcade_games.json

Adds (or replaces) every cartridge set whose cartridge type the core knows (plain ones,
machine config "neobase", and the encrypted / protected ones: CMC42 / CMC50, SMA, PCM2,
PVC, KOF 98, Fatal Fury 2, Metal Slug X, ...) and the "neogeo" BIOS entry the sets take
their BIOS from (parent "neogeo", so MAME's neogeo.zip next to the games or in the BIOS
folder). Each set's driver is "neogeo", or "neogeo:<MAME cartridge type>" (the machine
config's cartslot_fixed) for one with chips. The BIOS choices are optional regions; the
core takes the first one found (mainbios_*), so any one BIOS ROM is enough. Bootlegs,
sets using ROM_COPY or with undumped ROMs are skipped.
"""
import json
import re
import sys

REGION_NAMES = {
    "cslot1:maincpu": "maincpu", "cslot1:fixed": "fixed", "cslot1:audiocpu": "audiocpu",
    "cslot1:ymsnd:adpcma": "adpcma", "cslot1:ymsnd:adpcmb": "adpcmb", "cslot1:sprites": "sprites",
    "cslot1:audiocrypt": "audiocrypt",
}

# cartridge types the core has (rust/mimesys/src/arcade/neogeo/ng_prot.rs, Cart::by_name)
CARTS = {
    "rom", "rom_fatfur2", "rom_kof98", "rom_mslugx", "boot_sbp",
    "cmc42_zupapa", "cmc42_mslug3h", "cmc42_ganryu", "cmc42_s1945p", "cmc42_preisle2", "cmc42_bangbead",
    "cmc42_nitd", "cmc42_sengoku3", "cmc42_kof99k", "cmc50_kof2001", "cmc50_kof2000n", "cmc50_jockeygp",
    "sma_kof99", "sma_garou", "sma_garouh", "sma_mslug3", "sma_mslug3a", "sma_kof2k",
    "pcm2_mslug4", "pcm2_ms4p", "pcm2_rotd", "pcm2_pnyaa",
    "k2k2_kof2k2", "k2k2_kf2k2p", "k2k2_matrim", "k2k2_samsh5", "k2k2_sams5s",
    "pvc_mslug5", "pvc_svc", "pvc_kf2k3", "pvc_kf2k3h",
}
# (the fix layer comes from the sprite ROMs: no S ROM)
NO_S_ROM = {c for c in CARTS if c.split("_")[0] in ("cmc42", "cmc50", "sma", "pcm2", "pvc")} - {"pcm2_ms4p"} | {"k2k2_kof2k2", "k2k2_matrim", "k2k2_samsh5", "k2k2_sams5s"}
# machine configs with other hardware on the board (a dial, 4 players, mahjong panel)
OTHER_HARDWARE = {"popbounc", "irrmaze", "kizuna4p", "neogeo_mj", "vliner"}


def machine_carts(src):
    """machine config -> cartridge type, from its cartslot_fixed()"""
    out = {}
    for name, body in re.findall(r'^void \w+::(\w+)\(machine_config &config\)\s*\{(.*?)^\}', src, re.S | re.M):
        m = re.search(r'cartslot_fixed\(config,\s*"(\w+)"\)', body)
        if m and name not in OTHER_HARDWARE:
            out[name] = m.group(1)
    return out

# the BIOS ROMs the core knows, in the order it prefers them (MAME's default first)
BIOSES = [
    ("euro", "sp-s2.sp1", 0x20000, "9036d879", "4f5ed7105b7128794654ce82b51723e16e389543"),
    ("euro_s1", "sp-s.sp1", 0x20000, "c7f2fa45", "09576ff20b4d6b365e78e6a5698ea450262697cd"),
    ("us", "sp-u2.sp1", 0x20000, "e72943de", "5c6bba07d2ec8ac95776aa3511109f5e1e2e92eb"),
    ("us_e", "sp-e.sp1", 0x20000, "2723a5b5", "5dbff7531cf04886cde3ef022fb5ca687573dcb8"),
    ("asia", "sp-s3.sp1", 0x20000, "91b64be3", "720a3e20d26818632aedf2c2fd16c54f213543e1"),
    ("japan", "vs-bios.rom", 0x20000, "f0e8f27d", "ecf01eda815909f1facec62abf3594eaa8d11075"),
    ("japan_s2", "sp-j2.sp1", 0x20000, "acede59c", "b6f97acd282fd7e94d9426078a90f059b5e9dd91"),
    ("unibios40", "uni-bios_4_0.rom", 0x20000, "a7aab458", "938a0bda7d9a357240718c2cec319878d36b8f72"),
    ("unibios33", "uni-bios_3_3.rom", 0x20000, "24858466", "0ad92efb0c2338426635e0159d1f60b4473d0785"),
    ("unibios32", "uni-bios_3_2.rom", 0x20000, "a4e8b9b3", "c92f18c3f1edda543d264ecd0ea915240e7c8258"),
    ("unibios31", "uni-bios_3_1.rom", 0x20000, "0c58093f", "29329a3448c2505e1ff45ffa75e61e9693165153"),
    ("unibios30", "uni-bios_3_0.rom", 0x20000, "a97c89a9", "97a5eff3b119062f10e31ad6f04fe4b90d366e7f"),
]


def hexs(v):
    return "0x%X" % v


def bios_entry():
    regions = {}
    for key, name, size, crc, sha in BIOSES:
        regions["mainbios_" + key] = {
            "size": hexs(size), "optional": True,
            "roms": [{"name": name, "offset": "0x0", "size": hexs(size), "crc": crc, "sha1": sha, "step": "0x2", "group": 2, "swap": True}],
        }
    regions["audiobios"] = {"size": "0x20000", "roms": [
        {"name": "sm1.sm1", "offset": "0x0", "size": "0x20000", "crc": "94416d67", "sha1": "42f9d7ddd6c0931fd64226a60dc73602b2819dcf"}]}
    regions["fixedbios"] = {"size": "0x20000", "roms": [
        {"name": "sfix.sfix", "offset": "0x0", "size": "0x20000", "crc": "c2ea0cfd", "sha1": "fd4a618cdcdbf849374f0a50dd8efe9dbab706c3"}]}
    regions["zoomy"] = {"size": "0x20000", "roms": [
        {"name": "000-lo.lo", "offset": "0x0", "size": "0x20000", "crc": "5a86cff2", "sha1": "5992277debadeb64d1c1c64b0a92d9293eaf7e4a"}]}
    return {"title": "Neo-Geo MVS BIOS", "driver": "neogeo", "bios": True, "regions": regions}


def num(s):
    return int(s, 0)


HASH = re.compile(r'CRC\((\w+)\)\s*SHA1\((\w+)\)')


def parse_set(body, cart="rom"):
    """The set's regions, or None if it can't be described."""
    regions = {}
    cur = None
    last = None
    for line in body.split("\n"):
        line = line.split("//")[0].strip()
        if not line:
            continue
        if "NO_DUMP" in line or "ROM_COPY" in line:
            return None
        m = re.match(r'ROM_FILL\(\s*(\w+)\s*,\s*(\w+)\s*,\s*(\w+)\s*\)', line)
        if m:
            # zero: what a region starts as; anything else fills the region (the ROMs
            # loaded over it)
            if cur is not None and num(m.group(3)) != 0:
                cur["fill"] = hexs(num(m.group(3)))
            continue
        m = re.match(r'ROM_REGION\w*\(\s*(\w+)\s*,\s*"([^"]+)"\s*,?\s*([^)]*)\)', line)
        if m:
            name = REGION_NAMES.get(m.group(2))
            if name is None:
                cur = None  # (an MCU and the like: not needed)
                continue
            cur = {"size": hexs(num(m.group(1))), "roms": []}
            if "ERASEFF" in m.group(3):
                cur["fill"] = "0xff"
            regions[name] = cur
            continue
        m = re.match(r'NEO_BIOS_AUDIO_ENCRYPTED_(128|256|512)K\(\s*"([^"]+)"', line)
        if m:
            h = HASH.search(line)
            if not h:
                return None
            # the CMC50 decrypts this into the Z80's region
            regions["audiocpu"] = {"size": "0x90000", "fill": "0xff", "roms": []}
            regions["audiocrypt"] = {"size": "0x80000", "roms": [
                {"name": m.group(2), "offset": "0x0", "size": hexs(int(m.group(1)) * 1024), "crc": h.group(1), "sha1": h.group(2)}]}
            cur = None
            continue
        m = re.match(r'(NEO_SFIX_64K|NEO_SFIX_128K|NEO_BIOS_AUDIO_(64|128|256|512)K)\(\s*"([^"]+)"', line)
        if m:
            h = HASH.search(line)
            if not h:
                return None
            crc, sha = h.groups()
            if m.group(1).startswith("NEO_SFIX"):
                size = 0x10000 if m.group(1).endswith("64K") else 0x20000
                regions["fixed"] = {"size": "0x20000", "roms": [{"name": m.group(3), "offset": "0x0", "size": hexs(size), "crc": crc, "sha1": sha}]}
            else:
                size = int(m.group(2)) * 1024
                regions["audiocpu"] = {"size": hexs(0x10000 + size), "roms": [
                    {"name": m.group(3), "offset": "0x0", "size": hexs(size), "crc": crc, "sha1": sha, "reload": ["0x10000"]}]}
            cur = None
            continue
        m = re.match(r'(ROM_LOAD|ROM_LOAD16_WORD_SWAP|ROM_LOAD16_BYTE|ROM_LOAD32_BYTE|ROM_LOAD32_WORD_SWAP)\(\s*"([^"]+)"\s*,\s*(\w+)\s*,\s*(\w+)', line)
        if m:
            if cur is None:
                last = None
                continue
            h = HASH.search(line)
            if not h:
                return None
            rom = {"name": m.group(2), "offset": hexs(num(m.group(3))), "size": hexs(num(m.group(4))), "crc": h.group(1), "sha1": h.group(2)}
            kind = m.group(1)
            if kind == "ROM_LOAD16_WORD_SWAP":
                rom.update({"step": "0x2", "group": 2, "swap": True})
            elif kind == "ROM_LOAD16_BYTE":
                rom["step"] = "0x2"
            elif kind == "ROM_LOAD32_BYTE":
                rom["step"] = "0x4"
            elif kind == "ROM_LOAD32_WORD_SWAP":
                rom.update({"step": "0x4", "group": 2, "swap": True})
            cur["roms"].append(rom)
            last = rom
            continue
        m = re.match(r'ROM_CONTINUE\(\s*(\w+)\s*,\s*(\w+)\s*\)', line)
        if m:
            if last is None:
                if cur is None:
                    continue
                return None
            nxt = dict(last)
            nxt.pop("reload", None)
            nxt["file_offset"] = hexs(num(last.get("file_offset", "0x0")) + num(last["size"]))
            nxt["offset"] = hexs(num(m.group(1)))
            nxt["size"] = hexs(num(m.group(2)))
            cur["roms"].append(nxt)
            last = nxt
            continue
        m = re.match(r'ROM_RELOAD\(\s*(\w+)\s*,', line)
        if m:
            if last is None:
                if cur is None:
                    continue
                return None
            last.setdefault("reload", []).append(hexs(num(m.group(1))))
            continue
    for need in ("maincpu", "fixed", "audiocpu", "adpcma", "sprites"):
        if need not in regions:
            return None
        empty = not regions[need]["roms"]
        if empty and not (need == "fixed" and cart in NO_S_ROM) and not (need == "audiocpu" and "audiocrypt" in regions):
            return None
    return regions


def main():
    src = open(sys.argv[1]).read()
    out_path = sys.argv[2]
    db = json.load(open(out_path))
    games = re.findall(r'^GAME\(\s*(\w+),\s*(\w+),\s*(\w+),\s*(\w+),\s*(\w+),\s*(\w+),\s*(\w+),\s*(\w+),\s*"([^"]*)",\s*"([^"]*)"', src, re.M)
    blocks = dict(re.findall(r'ROM_START\(\s*(\w+)\s*\)(.*?)ROM_END', src, re.S))
    # drop what an earlier run added
    for k in [k for k, v in db.items() if v.get("driver") == "neogeo" or v.get("parent") == "neogeo"]:
        del db[k]
    carts = machine_carts(src)
    added = skipped = 0
    entries = {"neogeo": bios_entry()}
    for g in games:
        name, parent, machine, title = g[1], g[2], g[3], g[9]
        cart = carts.get(machine)
        if cart not in CARTS:
            continue
        regions = parse_set(blocks.get(name, ""), cart)
        if regions is None:
            skipped += 1
            print("skipped", name, file=sys.stderr)
            continue
        # (every set names its own: a clone can have other chips than its parent)
        e = {"title": title, "parent": parent, "regions": regions,
             "driver": "neogeo" if cart == "rom" else "neogeo:" + cart}
        entries[name] = e
        added += 1
    # (clones whose parent was skipped go too)
    for k in [k for k, v in entries.items() if v.get("parent") not in (None, "neogeo") and v["parent"] not in entries]:
        del entries[k]
        added -= 1
        skipped += 1
    db.update(entries)
    with open(out_path, "w") as f:
        json.dump(db, f, indent=1)
        f.write("\n")
    print(f"{added} Neo Geo sets added, {skipped} skipped", file=sys.stderr)


if __name__ == "__main__":
    main()
