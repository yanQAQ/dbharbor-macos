import type { CSSProperties, HTMLAttributes, ReactElement } from "react";
import { cn } from "@/lib/cn";

interface IconProps extends HTMLAttributes<HTMLElement> {
  size?: number;
  solid?: boolean;
}

export type HarborIcon = (props: IconProps) => ReactElement;

// 两层都由伪元素绘制。图标码不混入按钮名称、查找结果和复制的文本。
export function symbol(code: number, shaded = false): HarborIcon {
  const glyph = String.fromCodePoint(code);
  const shade = shaded ? String.fromCodePoint(code + 0x100) : undefined;
  return function SymbolIcon({ size = 24, className, solid, style, ...props }) {
    const label = props["aria-label"] || props["aria-labelledby"];
    return (
      <i
        role={label ? "img" : undefined}
        aria-hidden={label ? undefined : true}
        data-symbol={glyph}
        data-shade={shade}
        data-solid={solid || undefined}
        className={cn("harbor-icon", className)}
        style={{ "--icon-size": size + "px", ...style } as CSSProperties}
        {...props}
      />
    );
  };
}
