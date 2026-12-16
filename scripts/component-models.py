"""Generate the component cuboids and pixel-art materials with the Python standard library."""
import json
from pathlib import Path
import struct
import zlib

ASSETS = Path(__file__).resolve().parents[1] / "src/main/resources/assets"
MOD = ASSETS / "electromagnetism"
CEE = ASSETS / "electroenergetics"
ATLAS = "electromagnetism:block/component_materials"
COLORS = {
    "lead": "c5d3d6", "steel": "667684", "core": "37404c", "black": "23232e",
    "cream": "efdebb", "gold": "e9ae4e", "copper": "d97338", "brown": "723824",
    "red": "c93433", "blue": "245988", "navy": "183955", "green": "408966",
    "white": "fff7e0", "glass": "ee8339", "teal": "42bcb0", "tan": "d7b480",
    "NPN": "282d38", "PNP": "282d38", "N": "282d38", "P": "282d38",
    "105": "c93433", "10R": "283343", "4700": "183955", "450V": "183955",
    "wind": "d97338", "laminate": "465263", "slot": "b2c5d0", "dial": "d5ac5f",
}
GLYPHS = {
    "N": "57775", "P": "65644", "G": "74357", "D": "65556", "S": "74617",
    "R": "65655", "V": "55552", "0": "75557", "1": "26227", "4": "55711",
    "5": "74617", "7": "71122",
}


def tile(name):
    rgb = bytes.fromhex(COLORS[name])
    pixels = []
    for y in range(16):
        for x in range(16):
            light = [16, 0, -6, 4][(3*x + 5*y + x*y) % 4]
            if name in ("wind", "laminate"):
                light = [28, 3, -16, -48][y % 4]
            elif name == "glass":
                light = [0, 60, 18, -24][y // 4]
            elif name in ("slot", "dial") and 7 <= x <= 8 and 3 <= y <= 12:
                light = -108
            elif x == 0 or y == 0:
                light = 24
            elif x == 15 or y == 15:
                light = -28
            pixels.append(bytes(max(0, min(255, c + light)) for c in rgb))

    def label(word, x, y, size=1):
        for char in word:
            for row, bits in enumerate(GLYPHS[char]):
                for col in range(3):
                    if int(bits) & (4 >> col):
                        for i in range(size):
                            for k in range(size):
                                pixels[(y + row*size + i)*16 + x + col*size + k] = b"\xff\xf6\xdb"
            x += 4*size

    if name in ("N", "P", "NPN", "PNP"):
        stripe = bytes.fromhex(COLORS["teal" if name.startswith("N") else "red"])
        pixels[16:48] = [stripe]*32
        if len(name) == 1:
            label(name, 5, 4, 2)
            label("D", 1, 3)
            label("S", 1, 10)
            label("G", 12, 6)
        else:
            label(name, 2, 6)
    elif name in ("105", "10R", "4700", "450V"):
        label(name, 8 - 2*len(name), 5)
    return pixels


def atlas():
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    tiles = [tile(name) for name in COLORS]
    tiles.extend([tiles[0]] * (64 - len(tiles)))
    data = bytearray()
    for y in range(128):
        data.append(0)
        for x in range(128):
            data.extend(tiles[y//16*8 + x//16][y%16*16 + x%16])
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 128, 128, 8, 2, 0, 0, 0))
    (MOD / "textures/block/component_materials.png").write_bytes(
        png + chunk(b"IDAT", zlib.compress(data, 9)) + chunk(b"IEND", b""))


def face(color, rotation=0):
    index = list(COLORS).index(color)
    u, v = index % 8 * 2, index // 8 * 2
    result = {"texture": "#material", "uv": [u, v, u+2, v+2]}
    if rotation:
        result["rotation"] = rotation
    return result


class Model:
    def __init__(self):
        self.boxes = []

    def box(self, color, x, y, z, X, Y, Z, **marks):
        self.boxes.append((color, x, y, z, X, Y, Z, marks))

    def can(self, color, y, top, radius, bevel=1, **marks):
        lo, hi = 8-radius, 8+radius
        self.box(color, lo, y, lo+bevel, hi, top, hi-bevel)
        self.box(color, lo+bevel, y, lo, hi-bevel, top, lo+bevel, north=marks.get("north", color))
        self.box(color, lo+bevel, y, hi-bevel, hi-bevel, top, hi, south=marks.get("south", color))

    def leads(self, end, radius=.5):
        for x in (2, 14):
            self.box("steel", x-radius, 0, 8-radius, x+radius, 2-radius, 8+radius)
        for lo, hi in [(1, end), (16-end, 15)]:
            self.box("lead", lo, 2-radius, 8-radius, hi, 2+radius, 8+radius)

    def elements(self, turns):
        sides = ["north", "east", "south", "west"]
        for color, x, y, z, X, Y, Z, marks in self.boxes:
            for _ in range(turns):
                x, z, X, Z = 16-Z, x, 16-z, X
            faces = {sides[(i+turns)%4]: face(marks.get(side, color)) for i, side in enumerate(sides)}
            faces["up"] = face(marks.get("up", color), turns*90)
            faces["down"] = face(color)
            yield {"from": [x, y, z], "to": [X, Y, Z], "faces": faces}

    def save(self, name, scale, lift, cee=False, diode=False):
        folder = CEE / "models/block/electronics" if cee else MOD / "models/block"
        for flip in range(2 if diode else 1):
            for roll in range(2):
                suffix = "_flip"*flip + "_roll"*roll
                # CEE rotates the diode's Z axis in the opposite sense to X-axis devices.
                turns = (flip*2 + (-roll if diode else roll)) % 4
                write(folder / (name + suffix + ".json"), list(self.elements(turns)), scale, lift)


def write(path, elements, scale, lift, textures=None):
    path.parent.mkdir(parents=True, exist_ok=True)
    header = {"parent": "minecraft:block/block", "textures": {
        "material": ATLAS, "particle": ATLAS, **(textures or {})},
        "display": {"gui": {"rotation": [30, 225, 0], "translation": [0, lift, 0], "scale": [scale]*3}}}
    if "0" in header["textures"] or "scale" in header["textures"]:
        header["render_type"] = "minecraft:cutout"
    body = ",\n".join("    " + json.dumps(e, separators=(",", ":")) for e in elements)
    path.write_text(json.dumps(header, indent=2)[:-2] + ',\n  "elements": [\n' + body + '\n  ]\n}\n',
                    encoding="ascii")


def signal():
    m = Model()
    m.leads(4)
    for lo, hi, color in [(4, 4.75, "tan"), (4.75, 5.5, "brown"), (5.5, 6.25, "tan"),
                          (6.25, 7, "black"), (7, 7.75, "tan"), (7.75, 8.5, "red"),
                          (8.5, 10.5, "tan"), (10.5, 11.25, "gold"), (11.25, 12, "tan")]:
        m.box(color, lo, 1, 7, hi, 3, 9)
    m.save("signal_resistor", 1.2, 6)
    m = Model()
    m.leads(5)
    for x in (5, 10):
        m.box("core", x, .5, 6.5, x+1, 3.5, 9.5)
    for i in range(8):
        x = 6 + i*.5
        r = 1.35 if i % 2 else 1.15
        m.box("copper" if i % 2 else "brown", x, 2-r, 8-r, x+.5, 2+r, 8+r)
    m.save("signal_inductor", 1.2, 6)
    m = Model()
    m.leads(5.5)
    m.box("red", 5.5, 1, 7, 10.5, 5, 9, north="105", south="105")
    m.save("signal_capacitor", 1.2, 5)


def industrial():
    m = Model()
    for x in (2, 14):
        m.box("cream", x-1, 1, 7, x+1, 2.5, 9)
        m.box("gold", x-.75, 2.5, 7.25, x+.75, 3, 8.75, up="slot")
    m.box("steel", 3, 0, 3, 13, 1, 13)
    m.box("gold", 3, 1, 5, 13, 4, 11, south="10R", north="10R")
    for z in (5, 6.4, 7.8, 9.2, 10.6):
        m.box("gold", 3, 4, z, 13, 5.5, z+.4)
    for x in (3.5, 11.5):
        for z in (3.5, 11.5):
            m.box("steel", x, 1, z, x+1, 1.5, z+1, up="slot")
    m.save("power_resistor", .85, 3.5)
    m = Model()
    m.box("steel", 2, 0, 2, 14, 1, 14)
    m.box("laminate", 2, 1, 5, 14, 3, 7)
    m.box("laminate", 3, 1, 7, 13, 3, 9)
    m.box("laminate", 2, 1, 9, 14, 3, 11)
    m.box("laminate", 2, 11, 5, 14, 13, 11)
    for x in (2, 14):
        column = 2 if x == 2 else 12
        m.box("laminate", column, 5, 5, column+2, 11, 11)
        m.box("laminate", 3 if x == 2 else 12, 3, 7, 4 if x == 2 else 13, 5, 9)
        m.box("laminate", column, 3, 5, column+2, 5, 7)
        m.box("laminate", column, 3, 9, column+2, 5, 11)
        m.box("cream", x-1, 1, 7, x+1, 3, 9)
        m.box("gold", x-1, 3, 7, x+1, 4, 9, up="slot")
        for z in (5.5, 9.5):
            m.box("lead", column+.5, 13, z, column+1.5, 13.5, z+1, up="slot")
    for y in (3, 10):
        m.box("cream", 4, y, 3, 12, y+1, 13)
    for y in (4, 6, 8):
        m.box("wind", 4.25, y, 3.5, 11.75, y+2, 12.5)
    m.save("power_choke", .72, .75)
    m = Model()
    m.box("steel", 2, 0, 3, 14, 1, 13)
    m.can("navy", 1, 3, 5, 1.5)
    m.can("lead", 3, 4, 5.25, 1.5)
    m.can("navy", 4, 8, 5, 1.5, north="450V", south="450V")
    m.can("navy", 8, 12, 5, 1.5, north="4700", south="4700")
    m.can("steel", 12, 13, 5, 1.5)
    for x, color in [(5, "red"), (11, "black")]:
        m.box(color, x-1.25, 13, 6.75, x+1.25, 14, 9.25)
        m.box("gold", x-1, 14, 7, x+1, 15, 9, up="slot")
    m.save("dc_link_capacitor", .7, .25)


def diodes():
    # Node zero (cathode) is at z=3 before roll and flip.
    for name, segments in {
        "detector_diode": [(2, 5, .5, "lead"), (5, 5.5, 1, "glass"), (5.5, 6.5, 1, "black"),
                           (6.5, 10, 1, "glass"), (10, 11, 1, "gold"), (11, 14, .5, "lead")],
        "zener_diode": [(2, 4, 1, "lead"), (4, 4.5, 2, "blue"), (4.5, 5.5, 2, "white"),
                        (5.5, 6, 2, "blue"), (6, 6.5, 2, "teal"), (6.5, 12, 2, "blue"),
                        (12, 14, 1, "lead")],
    }.items():
        m = Model()
        for z, Z, r, color in segments:
            m.box(color, 8-r, 2-r, z, 8+r, 2+r, Z)
        if name == "detector_diode":
            for z in (3, 13):
                m.box("steel", 7.5, 0, z-.5, 8.5, 1.5, z+.5)
        m.save(name, 1.25, 6, diode=True)
    m = Model()
    m.box("steel", 3, 0, 4, 13, 1, 12)
    for x in (3, 4.5, 11, 12.5):
        m.box("lead", x, 1, 4, x+.5, 3, 12)
    for z in (2, 12):
        m.box("steel", 6.5, 0, z, 9.5, 2, z+2)
        m.box("gold", 7, 2, z, 9, 5, z+2, up="slot")
    for z, Z, r, color in [(4, 5, 2.5, "steel"), (5, 6, 3, "black"), (6, 7, 2.5, "cream"),
                           (7, 8, 3, "white"), (8, 9, 2.5, "cream"), (9, 10, 3, "white"),
                           (10, 11, 2.5, "cream"), (11, 12, 2.5, "steel")]:
        m.box(color, 8-r, 4-r, z, 8+r, 4+r, Z)
    m.save("high_voltage_rectifier", .9, 3, diode=True)


def semiconductors():
    for kind in ("NPN", "PNP"):
        m = Model()
        for x in (5, 8, 11):
            m.box("lead", x-.5, 0, 7.5, x+.5, 2, 8.5)
        m.box("black", 5, 2, 7, 11, 8, 10, south=kind)
        m.box("black", 6, 2, 6, 10, 8, 7, north=kind)
        m.save(kind.lower() + "_transistor", 1.4, 4)
    for kind in ("N", "P"):
        for suffix in ("", "_roll"):
            folder = MOD / "models/block"
            original = json.loads((folder / ("mosfet" + suffix + ".json")).read_text())
            original["elements"][0]["faces"]["up"] = face(kind, 90 if suffix else 0)
            write(folder / (kind.lower() + "_mosfet" + suffix + ".json"),
                  original["elements"], 1.05, 5, original["textures"])


def adjustable():
    for name in ("inductor", "capacitor"):
        m = Model()
        m.leads(5, .75)
        m.can("core", 1, 2.5, 3)
        if name == "inductor":
            for y in (2.5, 4.5):
                m.can("wind", y, y+2, 2.5)
        else:
            m.can("green", 2.5, 6.5, 3)
        m.can("core" if name == "inductor" else "lead", 6.5, 7.5, 3)
        m.box("gold", 6.5, 7.5, 6.5, 9.5, 8, 9.5, up="dial")
        m.save(name, 1, 3, cee=True)
    # The resistor renderer wraps three movable strips around a 4 by 4 cross section.
    m = Model()
    m.leads(3, 1)
    m.box("cream", 3, 0, 6, 13, 4, 10)
    for x in (3, 12.5):
        m.box("steel", x, 0, 4, x+.5, 4, 6)
        m.box("steel", x, 0, 10, x+.5, 4, 12)
    m.save("resistor", 1, 5, cee=True)


def potentiometer(redstone):
    name = "redstone_potentiometer" if redstone else "potentiometer"
    folder = CEE / "models/block" / name
    m = Model()
    m.box("core" if redstone else "cream", 2, 0, 2, 14, 1, 14)
    m.box("black" if redstone else "wind", 2.5, 1, 2.5, 13.5, 3.5, 13.5)
    for x in range(3, 13, 1 if redstone else 3):
        for z in (2, 13.5):
            m.box("steel" if redstone else "cream", x, 1, z, x+.5, 3.5, z+.5)
            m.box("steel" if redstone else "cream", z, 1, x, z+.5, 3.5, x+.5)
    m.box("steel" if redstone else "cream", 2, 3.5, 2, 14, 4, 14)
    # Keep the original scale and terminal artwork under CEE's moving pointer.
    elements = list(m.elements(0))
    elements[-1]["faces"]["up"] = {"uv": [1, 10, 7, 16], "rotation": 180, "texture": "#scale"}
    textures = {"scale": "electroenergetics:block/" + name}
    write(folder / "block.json", elements, .7, 0, textures)
    knob = Model()
    height = 5 if redstone else 7
    knob.box("steel", 6, 4, 6, 10, height, 10)
    knob.box("red" if redstone else "core", 5, height, 5, 11, height*2-3, 11, up="slot")
    knob.box("gold", 7.5, 4.65, 10, 8.5, 4.85, 12)
    if not redstone:
        knob.box("steel", 6, 11, 6, 10, 16, 10, up="slot")
    write(folder / "item.json", elements + list(knob.elements(0)), .68, 2 if redstone else 0, textures)


if __name__ == "__main__":
    atlas()
    signal()
    industrial()
    diodes()
    semiconductors()
    adjustable()
    potentiometer(False)
    potentiometer(True)
