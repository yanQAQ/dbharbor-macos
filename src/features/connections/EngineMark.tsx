import type { ConnectionKind } from "@/lib/types";
import { cn } from "@/lib/cn";

const marks = {
  sqlite: {
    surface: "bg-sky-500/10 text-sky-700 dark:text-sky-300",
    glyph: (
      <>
        <rect x="3" y="5" width="19" height="23" rx="3" fill="currentColor" opacity=".27" />
        <path
          d="M10 29Q13 4 30 2Q29 10 23 15L19 16L22 17Q20 21 14 23Q16 14 25 7Q15 12 11 29Z"
          fill="currentColor"
        />
      </>
    ),
  },
  postgres: {
    surface: "bg-indigo-500/10 text-[#38689a] dark:text-blue-300",
    glyph: (
      <g
        fill="none"
        stroke="currentColor"
        strokeWidth="2.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      >
        <path d="M12 19C5 26 4 18 2.7 11S7 2 13 5M20 5C31 1 33 10 24 20L22 17" />
        <path d="M10 18C6 8 12 2 19 5Q24 6 24 12L21 12L20 24Q20 29 15 29Q13 29 14 21Q10 25 6 22L12 18L14 17L14 12L10 11M20 19Q24 23 28 20Q26 25 21 23" />
        <path d="M12 14h.1M22 14h.1" strokeWidth="2.5" />
      </g>
    ),
  },
  mysql: {
    surface: "bg-cyan-500/10 text-cyan-700 dark:text-cyan-300",
    glyph: (
      <>
        <path
          d="M3 5Q12 4 17 9L22 8L21 12Q26 15 27 21L31 26L24 23L17 18L17 22L13 17L10 12Z"
          fill="currentColor"
        />
        <path d="M4 22Q12 19 23 27Q12 24 4 25Z" fill="#ed942e" />
        <circle cx="11" cy="9" r="1.1" fill="white" />
      </>
    ),
  },
  redis: {
    surface: "bg-red-500/10 text-red-600 dark:text-red-400",
    glyph: (
      <>
        {[19, 13, 7].map((y) => (
          <path
            key={y}
            d="M2 0L16-5L30 0V3L16 9L2 3Z"
            transform={`translate(0 ${y})`}
            fill="currentColor"
            stroke="white"
            strokeWidth=".8"
          />
        ))}
        <path d="M10 7L16 5L22 7L16 9Z" fill="white" />
      </>
    ),
  },
  mongo: {
    surface: "bg-emerald-500/10 text-emerald-600 dark:text-emerald-400",
    glyph: (
      <>
        <path d="M16 1C14 7 8 9 9 17Q10 24 16 28Q23 24 23 16C23 9 17 5 16 1Z" fill="currentColor" />
        <path d="M16 4Q32 19 16 28Z" fill="black" opacity=".13" />
        <path d="M16 12L17 31" stroke="currentColor" strokeWidth="1.5" />
        <path d="M16 12V27" stroke="white" opacity=".7" />
      </>
    ),
  },
  mssql: {
    surface: "bg-rose-500/10 text-rose-700 dark:text-rose-300",
    glyph: (
      <g stroke="currentColor" fill="none" strokeLinejoin="round" strokeWidth="1.3">
        <path d="M6 29Q17 15 26 13Q10 12 8 4Q17 0 24 6Q13 11 12 17Q23 16 28 23Z" />
        <path d="M6 29L12 17L19 25L18 16L28 23M12 17L26 13L14 10L24 6L8 4L18 10L20 4" />
      </g>
    ),
  },
};

export function EngineMark({ kind, className }: { kind: ConnectionKind; className?: string }) {
  const mark = marks[kind];
  return (
    <span
      aria-hidden
      className={cn(
        "inline-grid shrink-0 place-items-center rounded-xl",
        mark.surface,
        className ?? "size-10",
      )}
    >
      <svg viewBox="0 0 32 32" className="size-[68%]">
        {mark.glyph}
      </svg>
    </span>
  );
}
