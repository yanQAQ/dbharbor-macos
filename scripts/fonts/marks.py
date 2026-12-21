"""DBHarbor 的 24 × 24 图标原稿。顺序也是图标字体的码位顺序，新增项放在末尾。"""

from math import cos, pi, sin

marks = {}


def mark(name, line="", tone="", *, ink="", width=1.84):
    # line 是中心线，ink 是实心轮廓。tone 单独保留，可随主题与控件状态调整。
    marks[name] = (line, tone, ink, width)


def ring(x, y, r, ry=None):
    ry = r if ry is None else ry
    return f"M{x - r} {y}a{r} {ry} 0 1 0 {2 * r} 0a{r} {ry} 0 1 0 {-2 * r} 0Z"


def box(x, y, w, h, r=2):
    return (
        f"M{x + r} {y}h{w - 2 * r}q{r} 0 {r} {r}v{h - 2 * r}q0 {r} {-r} {r}"
        f"h{-w + 2 * r}q{-r} 0 {-r} {-r}v{-h + 2 * r}q0 {-r} {r} {-r}Z"
    )


def rays(n, r, outer, start=0):
    result = ""
    for i in range(n):
        a = 2 * pi * i / n + start

        def point(d, angle=a):
            return f"{12 + d * cos(angle):.3f} {12 + d * sin(angle):.3f}"

        result += f"M{point(r)}L{point(outer)}"
    return result


def spark(x, y, d):
    return (
        f"M{x} {y - d}Q{x + d * 0.12} {y - d * 0.12} {x + d} {y}"
        f"Q{x + d * 0.12} {y + d * 0.12} {x} {y + d}"
        f"Q{x - d * 0.12} {y + d * 0.12} {x - d} {y}"
        f"Q{x - d * 0.12} {y - d * 0.12} {x} {y - d}Z"
    )


# 导航。斜切角、分层盘片、弧形轨迹与品牌插画共用一套造型。
window = box(2.5, 3.5, 19, 17, 4)
disk = ring(12, 6, 8.6, 3.55)
clock = "M12 7V12L15.7 14.2"
circle = ring(12, 12, 9.35)
shield = "M12 2.2L20.3 5.4V11Q20.3 18 12 21.9Q3.7 18 3.7 11V5.4Z"
hexagon = "M10 2.8Q12 1.65 14 2.8L19.2 5.8Q21 6.8 21 9V15Q21 17.2 19.2 18.2L14 21.2Q12 22.35 10 21.2L4.8 18.2Q3 17.2 3 15V9Q3 6.8 4.8 5.8Z"
panel = "M3 5Q3 3 5 3H10V12H3ZM3 16H10V21H5Q3 21 3 19Z"
mark(
    "PanelsTopLeft",
    box(3, 3, 7, 10, 2.3) + box(3, 16, 7, 5, 2) + box(14, 11, 7, 10, 2.3),
    box(3, 3, 7, 10),
    ink=spark(17.5, 5, 4.75),
)
mark(
    "Database",
    disk
    + "M3.4 6V17.8C3.4 22.7 20.6 22.7 20.6 17.8V6M3.4 11.8C3.4 16.7 20.6 16.7 20.6 11.8",
    disk,
)
mark(
    "SquareTerminal",
    window + "M7 9L10 12L7 15M13 15H17",
    "M3 6Q3 3.5 8 3.5H17Q21.5 3.5 21.5 8V10L3 17Z",
)
mark(
    "Sparkles",
    spark(10, 13.2, 8.5),
    spark(10, 13.2, 8.5),
    ink=spark(18.3, 5.4, 4.6) + ring(19.5, 17.8, 1.45),
)
mark(
    "History",
    "M2.7 4.5V9.2H7.3M3.2 8.8A9.25 9.25 0 1 1 3.7 16.1" + clock,
    "M12 12V2.8A9.2 9.2 0 0 1 19.7 17Z",
)
mark(
    "Settings",
    hexagon + ring(12, 12, 3.65),
    hexagon + ring(12, 12, 3.65),
    ink=ring(12, 4.8, 0.95) + ring(12, 19.2, 0.95),
)
mark(
    "CircleHelp",
    circle + "M9 9C9 5.3 15.4 5.2 15.4 9C15.4 11.6 12 11.5 12 13.8",
    circle,
    ink=ring(12, 17.25, 1.1),
)
mark(
    "PanelLeftClose",
    window + "M8.8 3.7V20.3M16.8 9L13.6 12L16.8 15",
    box(2.6, 3.6, 6.2, 16.8),
)
mark(
    "PanelLeftOpen",
    window + "M8.8 3.7V20.3M13.8 9L17 12L13.8 15",
    box(2.6, 3.6, 6.2, 16.8),
)
mark("PanelRight", window + "M15.1 3.7V20.3", box(15, 3.7, 6.4, 16.6))
mark("LayoutDashboard", window + "M2.5 9H21.5M10 9V20", box(2.6, 3.6, 18.8, 5))
lens = ring(10.3, 10.3, 7.4)
stem = "M15.8 15.8L21 21"
mark("Search", lens + stem, lens, width=2)
mark("ZoomIn", lens + stem + "M7.1 10.3H13.5M10.3 7.1V13.5", lens)
mark("ZoomOut", lens + stem + "M7.1 10.3H13.5", lens)
mark("Sun", ring(12, 12, 5) + rays(8, 8, 10), ring(12, 12, 5))
crescent = "M20.9 14.1A9.4 9.4 0 1 1 9.9 3.1C7.5 10.3 13.7 16.5 20.9 14.1Z"
mark("Moon", crescent, crescent, ink=spark(17.5, 6.8, 4.2))
mark("Plus", "M4.3 12H19.7M12 4.3V19.7", width=2.2)
mark("X", "M5.7 5.7L18.3 18.3M5.7 18.3L18.3 5.7", width=2.1)
mark("ChevronRight", "M9 5.8L15.2 12L9 18.2", width=2.2)
mark("ChevronLeft", "M15 5.8L8.8 12L15 18.2", width=2.2)
mark("ChevronDown", "M5.8 9L12 15.2L18.2 9", width=2.2)
mark("ArrowUpRight", "M5.7 18.3L18 6M6.7 6H18V17.3", width=2.1)
mark("ArrowRight", "M3.5 12H20M13 5L20 12L13 19", width=2.1)
mark("ArrowLeft", "M20.5 12H4M11 5L4 12L11 19", width=2.1)
mark("ArrowDown", "M12 3.5V20M5 13L12 20L19 13", width=2.1)
mark("ArrowUp", "M12 20.5V4M5 11L12 4L19 11", width=2.1)
mark("CornerDownLeft", "M20 5V11Q20 14 17 14H4M9 9L4 14L9 19", width=2.1)
mark("Maximize", "M8 3H3V8M16 3H21V8M3 16V21H8M16 21H21V16")
mark(
    "ExternalLink",
    "M14 3H21V10M21 3L11 13M9 4H6Q3 4 3 7V18Q3 21 6 21H17Q20 21 20 18V15",
    box(3, 12, 8, 9),
)
mark(
    "LoaderCircle", "M12 2.8A9.2 9.2 0 1 1 3 13.8", ink=ring(4.8, 6.6, 1.5), width=2.45
)
mark(
    "RefreshCw",
    "M3.2 9A9.2 9.2 0 0 1 19.9 7.3L21 9M21 4.1V9H16M20.8 15A9.2 9.2 0 0 1 4.1 16.7L3 15M3 19.9V15H8",
)
mark("RotateCcw", "M3 3.6V9.2H8.6M3.3 9A9.1 9.1 0 1 1 4.4 17")
mark("Undo2", "M8 4.8L2.8 10L8 15.2M3 10H13C19 10 21 13.8 21 19.2")
star = "M12 2.2L15.2 8.4L22 9.6L17.1 14.5L18.2 21.3L12 18.1L5.8 21.3L6.9 14.5L2 9.6L8.8 8.4Z"
mark("Star", star, star)
mark(
    "Play",
    "M6 4.7Q6 2.5 8 3.6L20 10.8Q22 12 20 13.2L8 20.4Q6 21.5 6 19.3Z",
    "M6 3L21 12L6 21Z",
)
mark("Square", box(4, 4, 16, 16, 3), box(4, 4, 16, 16, 3))
mark("Terminal", "M4 5L11 12L4 19M13 19H20", width=2.2)
mark(
    "Braces",
    "M9 3Q6 3 6 6V9Q6 12 3 12Q6 12 6 15V18Q6 21 9 21M15 3Q18 3 18 6V9Q18 12 21 12Q18 12 18 15V18Q18 21 15 21",
)
mark("CodeXml", "M7 7L2 12L7 17M17 7L22 12L17 17M14.3 3L9.7 21")
mark("Hash", "M10 3L7 21M17 3L14 21M4 9H21M3 15H20")
mark(
    "SquareFunction",
    box(3, 3, 18, 18, 4) + "M16 7Q12 5 11.7 9L11 15Q10.6 18 8 17M8.5 11H15",
    box(3, 3, 18, 18, 4),
)
mark("AlignLeft", "M3 5H21M3 10H15M3 15H19M3 20H11")
mark("ListFilter", "M3 5H21M3 12H16M3 19H10", ink=ring(19.5, 19, 1.7))
mark("Filter", "M3 4H21L14.3 12V18.3L9.7 21V12Z", "M3 4H21L14.3 12H9.7Z")
mark("ListPlus", "M3 5H19M3 12H11M3 19H10M18 13V21M14 17H22")
mark(
    "ListTree",
    "M5 3V16Q5 19 8 19H11M5 7H11" + box(12, 4, 9, 6) + box(12, 16, 9, 6),
    box(12, 4, 9, 6),
)
mark("Table2", box(2.5, 3.5, 19, 17, 3) + "M3 9H21M9 9V20.5", box(2.5, 3.5, 19, 5.5))

# 数据操作与文件。
mark(
    "Columns3Cog",
    "M10 21H6Q3 21 3 18V6Q3 3 6 3H18Q21 3 21 6V9M9 3V21M15 3V9"
    + ring(17.5, 17, 3.4)
    + "M17.5 12V13.4M17.5 20.6V22M13 14.5L14.5 15.4M20.5 18.6L22 19.5M13 19.5L14.5 18.6M20.5 15.4L22 14.5",
    box(3, 3, 6, 18),
)
mark(
    "Server",
    box(3, 3, 18, 7) + box(3, 14, 18, 7) + "M12 6.5H17M12 17.5H17",
    box(3, 3, 18, 7),
    ink=ring(7, 6.5, 1.15) + ring(7, 17.5, 1.15),
)
mark(
    "Network",
    ring(12, 5, 3)
    + box(2, 16, 6.5, 5.5, 1.4)
    + box(15.5, 16, 6.5, 5.5, 1.4)
    + "M12 8V12M5.3 16V12H18.7V16",
    ring(12, 5, 3),
)
mark(
    "Workflow",
    box(3, 3, 7, 7)
    + box(14, 14, 7, 7)
    + "M6.5 10V15Q6.5 17.5 9 17.5H14M14 6.5H17.5V10",
    box(14, 14, 7, 7),
)
mark(
    "GitCompare",
    ring(6, 5, 2.6)
    + ring(18, 19, 2.6)
    + "M6 7.6V16Q6 19 9 19H11M18 16.4V8Q18 5 15 5H13M8.8 16.6L11.2 19L8.8 21.4M15.2 2.6L12.8 5L15.2 7.4",
    ring(18, 19, 2.6),
)
diskbase = box(2.5, 13, 19, 7, 2.5)
mark(
    "HardDrive",
    diskbase + "M2.8 14.4L5.5 5.6Q6 4 8 4H16Q18 4 18.5 5.6L21.2 14.4",
    diskbase,
    ink=ring(7, 16.5, 1.1) + ring(10.5, 16.5, 1.1),
)
mark(
    "HardDriveDownload",
    diskbase + "M12 2V10M8.3 6.7L12 10.4L15.7 6.7",
    diskbase,
    ink=ring(7, 16.5, 1.1) + ring(10.5, 16.5, 1.1),
)
mark(
    "Download",
    "M12 2.6V15M7 10L12 15L17 10M3 14V18Q3 21 6 21H18Q21 21 21 18V14",
    "M3 17H21V21H3Z",
)
mark(
    "Save",
    "M5 3H16L21 8V18Q21 21 18 21H6Q3 21 3 18V5Q3 3 5 3ZM8 3V9H15V3M7.5 20V14H16.5V20",
    box(8, 3, 7, 6, 0),
)
mark(
    "Camera",
    "M2 9Q2 6.5 5 6.5H7L9 3.5H15L17 6.5H19Q22 6.5 22 9V18Q22 20.5 19 20.5H5Q2 20.5 2 18Z"
    + ring(12, 13, 4.1),
    ring(12, 13, 4.1),
)
mark(
    "Copy",
    box(8, 8, 13, 13, 3)
    + "M4.8 15.8Q2.5 15.3 2.5 12.6V5.6Q2.5 2.5 5.6 2.5H12.6Q15.3 2.5 15.8 4.8",
    box(8, 8, 13, 13, 3),
)
mark(
    "Trash2",
    "M3 6H21M9 5V3H15V5M5.5 6L6.5 19Q6.7 21 9 21H15Q17.3 21 17.5 19L18.5 6M10 10.5V16.5M14 10.5V16.5",
    "M5.5 6H18.5L17.4 21H6.6Z",
)
pencil = "M3.2 20.8L4.3 15.7L16.6 3.4Q18.1 1.9 19.6 3.4L20.6 4.4Q22.1 5.9 20.6 7.4L8.3 19.7ZM14 6L18 10"
mark("Pencil", pencil, "M4 16L14 6L18 10L8 20Z")
mark("Edit3", pencil + "M13 21H21", "M4 16L14 6L18 10L8 20Z")
mark(
    "FolderOpen",
    "M3 18V6Q3 3.5 5 3.5H9L12 6.5H18Q20.5 6.5 20.5 8M3 18L5.4 11H22L19.5 18.6Q19 20.5 17 20.5H5Q3 20.5 3 18Z",
    "M5.4 11H22L19 20H3Z",
)
file = (
    "M4 5.5Q4 2.5 7 2.5H14L20 8.5V18.5Q20 21.5 17 21.5H7Q4 21.5 4 18.5ZM13.5 3V9H19.7"
)
fold = "M14 2.5L20 8.5H14Z"
mark("FileDown", file + "M12 11V17.5M9 14.5L12 17.5L15 14.5", fold)
mark("FileUp", file + "M12 17.5V11M9 14L12 11L15 14", fold)
mark("FilePlus2", file + "M12 11V17.5M8.8 14.3H15.2", fold)
mark("FileKey", file + ring(10, 12.3, 2) + "M11.6 14L15 17.4L16.4 16", fold)
mark(
    "FileJson2",
    file
    + "M10 11.4Q8.7 11.4 8.7 13.1L7.6 14.4L8.7 15.7Q8.7 17.4 10 17.4M14 11.4Q15.3 11.4 15.3 13.1L16.4 14.4L15.3 15.7Q15.3 17.4 14 17.4",
    fold,
    width=1.65,
)
mark(
    "Dices",
    box(2.5, 9, 12.5, 12.5, 3)
    + "M9 6Q9 2.5 12 2.5H18.5Q21.5 2.5 21.5 5.5V12Q21.5 15 18.3 15",
    box(2.5, 9, 12.5, 12.5, 3),
    ink="".join(
        ring(x, y, 1.07)
        for x, y in [(6, 12.5), (8.8, 15.3), (11.6, 18.1), (15.2, 6), (18.3, 9.2)]
    ),
)
mark(
    "KeyRound",
    ring(15.5, 8.5, 6.25) + "M10.8 12.7L3 20.5V21H7V18H10V15.5L12.2 13.3",
    ring(15.5, 8.5, 6.25),
    ink=ring(17, 7, 1.5),
)
mark(
    "LockKeyhole",
    box(4, 10, 16, 11.5, 3) + "M7.2 10V7A4.8 4.8 0 0 1 16.8 7V10M12 15V17.5",
    box(4, 10, 16, 11.5, 3),
    ink=ring(12, 14.6, 1.4),
)
eye = "M1.8 12Q6 4.8 12 4.8Q18 4.8 22.2 12Q18 19.2 12 19.2Q6 19.2 1.8 12Z"
mark("Eye", eye + ring(12, 12, 3.15), ring(12, 12, 3.15))
mark(
    "EyeOff",
    "M3 3L21 21M6.3 6.6Q3.7 8.4 1.8 12Q6 19.2 12 19.2Q15 19.2 17.6 17.4M10 5Q17 3.7 22.2 12L20.3 14.8M9.2 10Q7 16.6 14 14.8",
    ring(12, 12, 3.15),
)

# 反馈与安全。状态图标不依赖颜色来区分。
ok = "M7.7 12.1L10.8 15.1L16.6 9"
cross = "M9 9L15 15M9 15L15 9"
alert = "M12 7V12.8"
point = ring(12, 16.6, 1.18)
mark("ShieldCheck", shield + ok, shield)
mark("ShieldAlert", shield + alert, shield, ink=point)
mark("ShieldX", shield + cross, shield)
mark("CircleCheck", circle + ok, circle)
mark("CheckCircle2", circle + ok + "M17.7 4.7L19.5 2.9", circle)
mark("Check", "M3.5 12.3L9.3 18L20.7 6", width=2.3)
mark("CircleX", circle + cross, circle)
mark("CircleMinus", circle + "M7.6 12H16.4", circle)
mark("Ban", circle + "M5.5 5.5L18.5 18.5")
mark("Info", circle + "M11 11H12.3V16.7", circle, ink=ring(12, 7.3, 1.2))
octagon = "M8 2.7H16L21.3 8V16L16 21.3H8L2.7 16V8Z"
mark("OctagonAlert", octagon + alert, octagon, ink=point)
triangle = "M10.2 4.4Q12 1.1 13.8 4.4L21.5 18Q23 20.7 19.7 20.7H4.3Q1 20.7 2.5 18Z"
mark("TriangleAlert", triangle + "M12 9V13.2", triangle, ink=point)
mark("Clock", circle + clock, "M12 2.6V12L20 17A9.35 9.35 0 0 0 12 2.6Z")
mark(
    "CircleDashed",
    "".join(
        f"M{12 + 9 * cos(i * pi / 6)} {12 + 9 * sin(i * pi / 6)}A9 9 0 0 1 {12 + 9 * cos(i * pi / 6 + 0.23)} {12 + 9 * sin(i * pi / 6 + 0.23)}"
        for i in range(12)
    ),
)
mark("Activity", "M2 12H6.5L10 3.5L14 20.5L17.5 12H22", width=2.05)
mark(
    "Cpu",
    box(5, 5, 14, 14, 3)
    + box(9, 9, 6, 6, 1.5)
    + "".join(f"M{x} 2V5M{x} 19V22M2 {x}H5M19 {x}H22" for x in [9, 15]),
    box(9, 9, 6, 6),
)
mark(
    "Monitor", box(2, 3.5, 20, 13.5, 3) + "M8 21H16M12 17V21", box(2, 3.5, 20, 13.5, 3)
)
mark(
    "Wallet",
    "M20 8V6Q20 3.5 17 3.5H6Q3 3.5 3 6V18Q3 20.5 6 20.5H19Q21 20.5 21 18V8H5.8Q3 8 3 6M21 12H16.5Q14 12 14 14Q14 16 16.5 16H21",
    "M4 8H21V20H4Z",
)
mark(
    "SlidersHorizontal",
    "M2.5 7H6M12 7H21.5M2.5 17H12M18 17H21.5" + ring(9, 7, 3) + ring(15, 17, 3),
    ring(9, 7, 3) + ring(15, 17, 3),
)
mark(
    "Languages",
    "M2 6H14M8 3V6M12 6Q10.2 14 3 17M5 9Q7.5 13 11 14M12 21L17.2 9.8L22 21M14 17H20",
    width=1.75,
)
palette = "M21.5 11Q21.5 15 17.7 15H15.6Q13.2 15 14.2 17.5Q16 21.5 11.8 21.5A9.5 9.5 0 1 1 21.5 11Z"
mark(
    "Palette",
    palette,
    palette,
    ink=ring(7.2, 12, 1.25) + ring(10.2, 7.5, 1.25) + ring(15.7, 8.6, 1.25),
)
mark(
    "Keyboard",
    box(1.75, 5, 20.5, 14, 3) + "M8 15H16",
    box(1.75, 5, 20.5, 14, 3),
    ink="".join(
        ring(x, y, 0.93) for y in (9, 11.8) for x in (5.8, 8.9, 12, 15.1, 18.2)
    ),
)
bubble = "M7 3.5H17Q21.5 3.5 21.5 8V14Q21.5 18 17 18H10L4 21L4.3 17Q2.5 15.9 2.5 13.2V8Q2.5 3.5 7 3.5Z"
mark("MessageSquarePlus", bubble + "M9 10.8H15M12 7.8V13.8", bubble)
mark(
    "Send",
    "M2.5 10.3L21.5 2.5L14 21.5L10.5 13.5ZM10.5 13.5L21.5 2.5",
    "M10.5 13.5L21.5 2.5L14 21.5Z",
)
