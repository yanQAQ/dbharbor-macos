"""生成应用内的 WOFF2、组件映射和可独立使用的 TTF。运行方式见 README。"""

import base64
import json
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

import pathops
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.cu2quPen import Cu2QuPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.svgLib.path import parse_path
from fontTools.ttLib import TTFont
from marks import marks

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "output" / "type"
ASSETS = ROOT / "src" / "assets" / "fonts"
OUT.mkdir(parents=True, exist_ok=True)
ASSETS.mkdir(parents=True, exist_ok=True)


def to_shape(data, scale, baseline, stroke=0):
    path = pathops.Path()
    parse_path(data, path.getPen())
    path = path.transform(scale, 0, 0, -scale, 0, baseline)
    if stroke:
        path.stroke(
            stroke * scale, pathops.LineCap.ROUND_CAP, pathops.LineJoin.ROUND_JOIN, 3
        )
        path.convertConicsToQuads(0.25)
    else:
        path.fillType = pathops.FillType.EVEN_ODD
    path.simplify(clockwise=True)
    return path


def glyphs(family, data, units, ascent):
    # 采用整数坐标。前端行高等于 em，两个图层在同一坐标系中堆叠。
    font = FontBuilder(units, isTTF=True)
    font.font.recalcTimestamp = False
    font.font["head"].created = font.font["head"].modified = 3869942400
    mapping, outlines, metrics = {}, {}, {}
    for code, (shape, width) in {None: (pathops.Path(), units), **data}.items():
        name = ".notdef" if code is None else f"uni{code:04X}"
        pen = TTGlyphPen(None)
        shape.draw(Cu2QuPen(pen, max_err=0.5))
        outlines[name] = pen.glyph()
        metrics[name] = width, round(shape.bounds[0])
        if code is not None:
            mapping[code] = name
    font.setupGlyphOrder(list(outlines))
    font.setupCharacterMap(mapping)
    font.setupGlyf(outlines)
    font.setupHorizontalMetrics(metrics)
    font.setupHorizontalHeader(ascent=ascent, descent=ascent - units)
    font.setupOS2(
        sTypoAscender=ascent,
        sTypoDescender=ascent - units,
        sTypoLineGap=0,
        usWinAscent=ascent,
        usWinDescent=units - ascent,
    )
    filename = family.replace(" ", "")
    font.setupNameTable(
        {
            "familyName": family,
            "styleName": "Regular",
            "fullName": family,
            "uniqueFontIdentifier": f"{family} Regular 1.0",
            "psName": filename + "-Regular",
            "version": "Version 1.000",
        }
    )
    font.setupPost()
    font.setupMaxp()
    font.save(OUT / f"{filename}.ttf")
    font.font.flavor = "woff2"
    font.save(ASSETS / f"{filename}.woff2")


def symbols():
    if len(marks) > 256:
        raise ValueError("主码位将与双层填充重叠，请先扩展码位表。")
    data = {}
    rows = []
    exports = [
        "// 由 scripts/fonts/build.py 生成。图标原稿见同目录的 marks.py。",
        'import { symbol } from "./symbol";',
        'export type { HarborIcon } from "./symbol";',
        "",
    ]
    for i, (name, (line, tone, ink, weight)) in enumerate(marks.items()):
        code = 0xE000 + i
        shape = to_shape(line, 50, 1000, weight)
        if ink:
            shape.addPath(to_shape(ink, 50, 1000))
            shape.simplify(clockwise=True)
        assert shape.area and shape.bounds[0] >= 0 and shape.bounds[2] <= 1200, name
        assert shape.bounds[1] >= -200 and shape.bounds[3] <= 1000, name
        data[code] = (shape, 1200)
        if tone:
            data[code + 256] = (to_shape(tone, 50, 1000), 1200)
        # 先导出主轮廓，第二层保留给选中态和半透明填充。
        args = f"0x{code:x}" + (", true" if tone else "")
        exports.append(f"export const {name} = symbol({args});")
        rows.append(
            {
                "name": name,
                "code": f"{code:04X}",
                "shade": f"{code + 256:04X}" if tone else None,
            }
        )
    glyphs("Harbor Symbols", data, 1200, 1000)
    (OUT / "codepoints.json").write_text(json.dumps(rows, indent=2) + "\n")
    (ROOT / "src/components/ui/icons.ts").write_text("\n".join(exports) + "\n")


def lettering():
    # DBHarbor 专用字标。字腔呈圆角矩形，H 的起伏横画呼应浪纹图标。
    paths = {
        "D": (
            748,
            "M52 0H375Q697 0 697 315V405Q697 720 375 720H52Z M200 135V585H369Q545 585 545 402V318Q545 135 369 135Z",
        ),
        "B": (
            701,
            "M52 0H427Q640 0 640 192Q640 297 551 342Q665 379 665 507Q665 720 430 720H52Z M198 128V287H399Q492 287 492 206Q492 128 398 128Z M198 411V592H410Q513 592 513 500Q513 411 409 411Z",
        ),
        "H": (
            756,
            "M52 0H201V310C325 310 387 200 555 200V0H704V720H555V345C427 345 348 455 201 455V720H52Z",
        ),
        "a": (
            602,
            "M288 175Q402 175 435 250L446 186H559V720H446L435 653Q391 731 282 731Q32 731 32 472V433Q32 175 288 175Z M170 441V466Q170 608 297 608Q423 608 423 466V441Q423 298 297 298Q170 298 170 441Z",
        ),
        "r": (
            402,
            "M45 186H162L175 269Q209 182 330 182H383V315H311Q187 315 187 446V720H45Z",
        ),
        "b": (
            618,
            "M45 0H185V240Q237 175 344 175Q586 175 586 429V477Q586 731 344 731Q226 731 172 650L160 720H45Z M184 437V469Q184 608 315 608Q447 608 447 469V437Q447 298 315 298Q184 298 184 437Z",
        ),
        "o": (
            608,
            "M304 175Q576 175 576 433V473Q576 731 304 731Q32 731 32 473V433Q32 175 304 175Z M170 438V468Q170 608 304 608Q438 608 438 468V438Q438 298 304 298Q170 298 170 438Z",
        ),
        "_": (492, "M32 640H469L425 743H-12Z"),
    }
    glyphs(
        "Harbor Display",
        {ord(c): (to_shape(d, 1, 720), w) for c, (w, d) in paths.items()},
        1000,
        810,
    )


def gallery():
    html = Path(__file__).with_name("gallery.html").read_text()
    for family in ("Symbols", "Display"):
        content = (ASSETS / f"Harbor{family}.woff2").read_bytes()
        html = html.replace(f"@{family.upper()}@", base64.b64encode(content).decode())
    rows = (OUT / "codepoints.json").read_text().rstrip()
    html = html.replace("@DATA@", rows.replace("\n", "\n    "))
    (OUT / "DBHarbor-Icons.html").write_text(html)


def package():
    # 按字体的最终轮廓导出独立矢量文件，设计软件无需先安装字体。
    with (
        TTFont(OUT / "HarborSymbols.ttf") as font,
        ZipFile(OUT / "DBHarbor-Type.zip", "w") as bundle,
    ):

        def add(filename, data):
            bundle.writestr(ZipInfo(filename), data, compress_type=ZIP_DEFLATED)

        for filename in (
            "DBHarbor-Icons.html",
            "codepoints.json",
            "HarborDisplay.ttf",
            "HarborSymbols.ttf",
        ):
            add(filename, (OUT / filename).read_bytes())
        for filename in ("HarborDisplay.woff2", "HarborSymbols.woff2"):
            add(filename, (ASSETS / filename).read_bytes())

        cmap = font.getBestCmap()
        shapes = font.getGlyphSet()
        for item in json.loads((OUT / "codepoints.json").read_text()):
            paths = []
            for layer in ("code", "shade"):
                if not item[layer]:
                    continue
                pen = SVGPathPen(shapes)
                shapes[cmap[int(item[layer], 16)]].draw(pen)
                opacity = ' opacity="0.22"' if layer == "shade" else ""
                paths.append(f'<path{opacity} d="{pen.getCommands()}"/>')
            svg = (
                '<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 1200 1200">'
                '<g fill="currentColor" transform="translate(0 1000) scale(1 -1)">'
                + "".join(paths)
                + "</g></svg>\n"
            )
            add(f"svg/{item['name']}.svg", svg)


if __name__ == "__main__":
    symbols()
    lettering()
    gallery()
    package()
