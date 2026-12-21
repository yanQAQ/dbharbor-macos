import core from "@/assets/core.webp";

const rings = [
  { rx: 185, ry: 71, tilt: -16 },
  { rx: 245, ry: 106, tilt: -16 },
  { rx: 322, ry: 145, tilt: -16 },
];

// 这些轨道在图形两边延伸，光点沿轨道移动；所有效果都在工作台范围内。
export function DataCore() {
  return (
    <div className="data-core" aria-hidden="true">
      <svg className="core-field" preserveAspectRatio="none" viewBox="0 0 680 380" fill="none">
        <defs>
          <linearGradient id="orbit-stroke" x1="0" x2="1" y1="0" y2="0.5">
            <stop stopColor="#8faef3" stopOpacity=".08" />
            <stop offset=".35" stopColor="#97b4eb" stopOpacity=".5" />
            <stop offset=".8" stopColor="#fb9251" stopOpacity=".65" />
            <stop offset="1" stopColor="#fb9251" stopOpacity=".04" />
          </linearGradient>
          <pattern id="core-matrix" width="18" height="18" patternUnits="userSpaceOnUse">
            <circle cx="1" cy="1" r=".85" fill="currentColor" opacity=".2" />
          </pattern>
        </defs>
        <path d="M0 0h680v380H0z" fill="url(#core-matrix)" />
        {rings.map(({ rx, ry, tilt }, index) => (
          <g key={rx} transform={`rotate(${tilt} 340 190)`}>
            <ellipse
              cx="340"
              cy="190"
              rx={rx}
              ry={ry}
              stroke="url(#orbit-stroke)"
              strokeWidth=".8"
            />
            <ellipse
              cx="340"
              cy="190"
              rx={rx}
              ry={ry}
              pathLength="1000"
              strokeDasharray="3 997"
              strokeLinecap="round"
              strokeWidth="3.5"
              className={`core-signal signal-${index}`}
            />
          </g>
        ))}
        <path
          d="M11 322 Q 110 245 296 224 T 670 64 M105 350 Q 160 264 338 217 T 660 108"
          stroke="url(#orbit-stroke)"
          strokeDasharray="1 5"
          strokeWidth="1.8"
        />
      </svg>
      <img src={core} width="840" height="840" alt="" draggable={false} />
    </div>
  );
}
