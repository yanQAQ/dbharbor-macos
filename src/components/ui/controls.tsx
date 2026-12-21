import type {
  ComponentPropsWithRef,
  ReactNode,
  SelectHTMLAttributes,
  TextareaHTMLAttributes,
} from "react";
import { ChevronDown } from "@/components/ui/icons";
import { cn } from "@/lib/cn";

const CONTROL =
  "rounded-[10px] border border-neutral-200 bg-neutral-50 text-[13px] text-neutral-900 placeholder:text-neutral-400 focus:border-brand focus:outline-none disabled:bg-neutral-100 disabled:text-neutral-500 dark:border-neutral-800 dark:bg-neutral-950 dark:text-neutral-100 dark:placeholder:text-neutral-500 dark:disabled:bg-neutral-900";

export function Input({ className, ...rest }: ComponentPropsWithRef<"input">) {
  return <input className={cn("ui-control", CONTROL, "h-8 px-2.5", className)} {...rest} />;
}

export function TextArea({ className, ...rest }: TextareaHTMLAttributes<HTMLTextAreaElement>) {
  return (
    <textarea className={cn("ui-control", CONTROL, "px-2.5 py-2 leading-5", className)} {...rest} />
  );
}

/** 原生 select：键盘和触摸板行为由系统提供，这里只统一外观。 */
export function Select({
  className,
  wrapperClassName,
  children,
  ...rest
}: SelectHTMLAttributes<HTMLSelectElement> & { wrapperClassName?: string }) {
  return (
    <span className={cn("relative inline-flex", wrapperClassName)}>
      <select
        className={cn("ui-control", CONTROL, "h-8 appearance-none pl-2.5 pr-7", className)}
        {...rest}
      >
        {children}
      </select>
      <ChevronDown
        className="pointer-events-none absolute right-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-neutral-500"
        aria-hidden
      />
    </span>
  );
}

/** macOS 风格的开关。 */
export function Toggle({
  checked,
  onChange,
  label,
  description,
  disabled = false,
}: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  label: string;
  description?: ReactNode;
  disabled?: boolean;
}) {
  return (
    <div className="flex items-start justify-between gap-6 py-1">
      <span className="min-w-0">
        <span className="block text-[13px] font-medium">{label}</span>
        {description && (
          <span className="block text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            {description}
          </span>
        )}
      </span>
      <button
        type="button"
        role="switch"
        aria-checked={checked}
        aria-label={label}
        disabled={disabled}
        onClick={() => onChange(!checked)}
        className={cn(
          "relative flex items-center mt-0.5 h-5 w-9 shrink-0 cursor-pointer rounded-full transition-colors focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand disabled:cursor-not-allowed disabled:opacity-50",
          checked ? "bg-brand" : "bg-neutral-300 dark:bg-neutral-700",
        )}
      >
        <span
          className={cn(
            "absolute top-0.5 h-4 w-4 rounded-full bg-white shadow transition-transform",
            checked ? "translate-x-[18px]" : "translate-x-0.5",
          )}
        />
      </button>
    </div>
  );
}
