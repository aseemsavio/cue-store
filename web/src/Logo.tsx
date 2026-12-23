import { useId } from 'react'

export function Logo({ size = 28 }: { size?: number }) {
  const maskId = `cue-logo-${useId().replace(/:/g, '')}`

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 32 32"
      fill="none"
      aria-hidden="true"
      className="logo-mark"
    >
      <defs>
        <mask id={maskId}>
          <rect width="32" height="32" fill="white" />
          <circle cx="20.5" cy="19.5" r="3.4" fill="black" />
        </mask>
      </defs>
      <g mask={`url(#${maskId})`}>
        <rect
          x="4"
          y="4.5"
          width="17"
          height="17"
          rx="5.5"
          fill="currentColor"
          opacity="0.45"
          transform="rotate(-8 12.5 13)"
        />
        <rect x="11.5" y="10.8" width="17" height="17" rx="5.5" fill="currentColor" />
      </g>
    </svg>
  )
}
