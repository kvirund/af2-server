"""Fills in the `types` of every species in config/fish.json.

The client keeps the list of fish types in `fishLang.txt`, section `[TYPES]`:
1 Мирная, 2 Хищная, 4 Карповая, 15 Мелкая, 20 Донная and so on. Which fish
carries which of them lived on the original server, but the game showed them on
the fish's card, and two guides wrote them down. So the names come from the
client and the lists from the guides:

  "Водоёмы, обитатели, наживки, ресурсы" puts them one a line under every fish;
  "Клевалка от Элиаса" puts them on the fish's own line, separated by commas.

What the two say is taken together. Where Элиас writes «Пока без свойств», the
fish really had none.

The server needs them for `klevprop`: hooks, floats, lines, feeders, lures and
groundbait all name the types of fish they pull in or scare off.

Run it after tools/gen_fish.py, which writes everything else:

  python tools/gen_fish_types.py guides/steam-guide-922250351.txt \
      "<game>/AFCGame_Data/StreamingAssets/Localization/Russian/fishLang.txt" \
      config/fish.json guides/steam-guide-1102257736.txt

It rewrites the `types` of each species in place and leaves the rest of the
file alone, so it is safe to run again.
"""
import json, re, sys

guide_path, lang_path, fish_path = sys.argv[1:4]
chart_path = sys.argv[4] if len(sys.argv) > 4 else None
sys.stdout.reconfigure(encoding="utf-8")


def read(path):
    with open(path, "rb") as handle:
        raw = handle.read()
    for encoding in ("utf-8-sig", "utf-8", "cp1251"):
        try:
            return raw.decode(encoding)
        except UnicodeDecodeError:
            pass
    raise SystemExit(f"{path}: not UTF-8 and not cp1251")


def norm(name):
    return re.sub(r"\s+", " ", name.replace("ё", "е").replace("Ё", "Е").lower()).strip()


# The client's own table, `type_<id>=<name>`, up to the unique traits (100+),
# which belong to one fish each and are not types of fish.
lang = read(lang_path)
types = {}
for id_text, name in re.findall(r"^type_(\d+)=(.+)$", lang, re.M):
    if int(id_text) < 100:
        types[norm(name)] = int(id_text)
if not types:
    raise SystemExit(f"{lang_path}: no [TYPES] section")

# Where the guide and the client spell one differently.
ALIASES = {"гигантская": "гиганская", "холоднолюбивая": "холодолюбивая"}

# Headings that end a fish's list of traits.
SECTIONS = ("Наживки", "Блесны", "Твистеры", "Водоёмы", "Ресурсы")

# Species blocks of the guide: the name, the line of weights, then one trait a
# line until «Наживки:».
guide = read(guide_path)
body = guide[guide.index("ОБИТАТЕЛИ"):]
body = body[: body.index("НАЖИВКИ")] if "НАЖИВКИ" in body else body
lines = [line.strip() for line in body.splitlines()]

traits_by_name = {}
unknown = set()
name = None
collecting = False
for line in lines:
    if not line:
        continue
    if line.startswith(SECTIONS) or "|" in line:
        collecting = False
        continue
    if re.match(r"^[-\d]", line):
        # The weights line opens a fish; what follows are its traits.
        collecting = name is not None
        continue
    if collecting:
        key = norm(line)
        key = ALIASES.get(key, key)
        if key in types:
            # Keyed the same way as the other guide's pass below, so that what
            # the two say is added together and not overwritten.
            traits_by_name.setdefault(norm(name), set()).add(types[key])
        elif key != "-":
            unknown.add(line.strip())
        continue
    name = line

fish = json.load(open(fish_path, encoding="utf-8"))
by_name = {norm(species["name"]): species for species in fish["species"]}

# The other guide, where a fish's types sit on its own line: «Амур белый
# выносливая, крупная, промысловая, карповая, мирная». Longest name first, so
# «Карась золотой» is not read as «Карась».
if chart_path:
    chart = read(chart_path)
    names = sorted(by_name, key=len, reverse=True)
    for line in chart.splitlines():
        head = norm(line)
        name = next((one for one in names if head.startswith(one)), None)
        if name is None:
            continue
        rest = head[len(name):].lstrip(" -—:")
        # «Пока без свойств (мутант)» keeps its one type in brackets.
        for word in re.split(r"[,;()]", rest):
            key = ALIASES.get(norm(word), norm(word))
            if key in types:
                traits_by_name.setdefault(name, set()).add(types[key])

filled, missing = 0, []
for name, found in sorted(traits_by_name.items()):
    species = by_name.get(norm(name))
    if species is None:
        continue
    species["types"] = sorted(found)
    filled += 1
for species in fish["species"]:
    if not species.get("types"):
        species["types"] = []
        missing.append(species["name"])

# Written the way gen_fish.py writes it: one species a line, keys in order.
ORDER = [
    "id", "name", "smallGrams", "largeGrams", "trophyGrams", "minDepthCm", "maxDepthCm",
    "nearBottom", "likesDepth", "nightFactor", "hardy", "share", "types", "baits",
]
out = ["{\n  \"species\": ["]
rows = []
for species in fish["species"]:
    ordered = {key: species[key] for key in ORDER if key in species}
    ordered.update({key: value for key, value in species.items() if key not in ORDER})
    rows.append("    " + json.dumps(ordered, ensure_ascii=False))
out.append(",\n".join(rows))
out.append("  ],\n  \"locations\": {")
places = []
for location, ids in fish["locations"].items():
    places.append(f"    \"{location}\": " + json.dumps(ids, ensure_ascii=False))
out.append(",\n".join(places))
out.append("  }\n}")
# .gitattributes keeps config/*.json with CRLF in the working copy: players edit
# them by hand on Windows.
with open(fish_path, "w", encoding="utf-8", newline="\r\n") as handle:
    handle.write("\n".join(out) + "\n")

print(f"{filled} of {len(fish['species'])} species got their types, {len(missing)} left without any")
if missing:
    print("  no traits in the guide:", ", ".join(missing))
if unknown:
    print("  lines that are not a known type:", ", ".join(sorted(unknown)[:20]))
