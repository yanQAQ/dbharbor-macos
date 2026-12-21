import { LoaderCircle } from "@/components/ui/icons";

/** 行内的"正在读取"指示。 */
export function Loading({ label }: { label: string }) {
  return (
    <p
      className="flex items-center gap-2 text-[13px] text-neutral-500 dark:text-neutral-400"
      role="status"
    >
      <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
      {label}
    </p>
  );
}
