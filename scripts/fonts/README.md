# DBHarbor 字标与图标

应用直接加载 `src/assets/fonts/` 下的两份 WOFF2，日常开发和运行无需安装字体或 Python 依赖。

- Harbor Display 只包含字标 `DBHarbor_` 所用的字形。H 的波浪横画呼应应用图标。中文界面沿用苹方，SQL 编辑器使用系统等宽字体。
- Harbor Symbols 收录 96 个界面图标。主轮廓从 U+E000 起，带填充的图标在主码位加 0x100 处存放第二层。六种数据库的彩色标识由 `EngineMark` 单独绘制。

## 在应用中使用

从 `@/components/ui/icons` 导入组件，如 `<Database size={20} />`。用 `size` 或同尺寸的宽高工具类指定正方形画布。图标继承文字颜色，`solid` 让第二层完全不透明。只有图标的按钮应在按钮上标注可访问名称，装饰图标默认对读屏软件隐藏。

## 修改与生成

在项目根目录执行以下命令。虚拟环境可放在任意项目外目录。

```bash
python3 -m venv /tmp/harbor-fonts
/tmp/harbor-fonts/bin/python -m pip install fonttools==4.69.1 brotli==1.2.1 skia-pathops==0.9.2
/tmp/harbor-fonts/bin/python -B scripts/fonts/build.py
pnpm check
```

编辑 `marks.py` 中 24 × 24 网格的路径。参数 `line` 表示描边中心线，`ink` 表示实心形状，`tone` 表示独立填充。新图标放在末尾以保留已有码位。字标轮廓位于 `build.py` 的 `lettering()`。

脚本会更新应用字体和 `src/components/ui/icons.ts`，同时在 `output/type/` 下生成 TTF、`codepoints.json` 和带有内嵌字体的 `DBHarbor-Icons.html`。在浏览器中打开该文件即可离线检查两种明暗背景和四种字号。悬停、点击或使用 Tab 聚焦图标可查看名称与码位。

`DBHarbor-Type.zip` 汇集字体、交互预览、码位表和按组件命名的独立 SVG。SVG 使用字体的最终轮廓，保留独立的填充层，可以直接导入设计软件。
