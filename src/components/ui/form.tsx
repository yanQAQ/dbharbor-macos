import { useTranslate } from "@/lib/useTranslate";
import { useState, type ReactNode } from "react";
import { Eye, EyeOff, type HarborIcon } from "@/components/ui/icons";
import type { SecretDraft } from "@/lib/secretDraft";

/** 表单里的一组字段，带一个标题。 */
export function FormSection({
  icon: Icon,
  title,
  children,
}: {
  icon: HarborIcon;
  title: string;
  children: ReactNode;
}) {
  return (
    <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
      <h3 className="flex items-center gap-2 text-[13px] font-semibold">
        <Icon className="h-4 w-4 text-neutral-500 dark:text-neutral-400" aria-hidden />
        {title}
      </h3>
      {children}
    </section>
  );
}

/** 一个字段：标签、控件、说明。 */
export function Field({
  label,
  htmlFor,
  hint,
  children,
}: {
  label: string;
  htmlFor?: string;
  hint?: ReactNode;
  children: ReactNode;
}) {
  const className = "text-xs font-medium text-neutral-600 dark:text-neutral-400";
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      {htmlFor ? (
        <label htmlFor={htmlFor} className={className}>
          {label}
        </label>
      ) : (
        <span className={className}>{label}</span>
      )}
      {children}
      {hint && <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">{hint}</p>}
    </div>
  );
}

/** 密码类的输入框：默认遮住，可以临时显示；编辑已有记录时可以勾"保存时清除"。 */
export function SecretField({
  id,
  label,
  field,
  stored,
  onChange,
  onClear,
}: {
  id: string;
  label: string;
  field: SecretDraft;
  /** 编辑的是已存在的记录：钥匙串里可能存着这一项，给出"清除"的选项。 */
  stored: boolean;
  onChange: (value: string) => void;
  onClear: (clear: boolean) => void;
}) {
  const t = useTranslate();
  const [shown, setShown] = useState(false);
  return (
    <Field label={label} htmlFor={id} hint={stored && !field.clear ? t("secret.hint") : undefined}>
      <div className="relative">
        <input
          id={id}
          type={shown ? "text" : "password"}
          value={field.value}
          disabled={field.clear}
          onChange={(event) => onChange(event.target.value)}
          placeholder={field.clear ? t("secret.pending") : stored ? t("secret.saved") : undefined}
          autoComplete="new-password"
          spellCheck={false}
          className="h-8 w-full rounded-md border border-neutral-300 bg-white px-2.5 pr-9 text-[13px] text-neutral-900 placeholder:text-neutral-400 focus:border-brand focus:outline-none disabled:bg-neutral-100 disabled:text-neutral-500 dark:border-neutral-700 dark:bg-neutral-950 dark:text-neutral-100 dark:placeholder:text-neutral-600 dark:disabled:bg-neutral-900"
        />
        <button
          type="button"
          aria-label={t(shown ? "secret.hide" : "secret.show") + " · " + label}
          title={shown ? t("secret.hide") : t("secret.show")}
          onClick={() => setShown((current) => !current)}
          className="absolute top-1/2 right-1.5 -translate-y-1/2 rounded p-1 text-neutral-400 hover:text-neutral-700 dark:hover:text-neutral-200"
        >
          {shown ? (
            <EyeOff className="h-4 w-4" aria-hidden />
          ) : (
            <Eye className="h-4 w-4" aria-hidden />
          )}
        </button>
      </div>
      {stored && (
        <label className="flex items-center gap-1.5 text-xs text-neutral-600 dark:text-neutral-400">
          <input
            type="checkbox"
            checked={field.clear}
            disabled={field.value !== ""}
            onChange={(event) => onClear(event.target.checked)}
            className="accent-brand"
          />
          {t("secret.clear", { label })}
        </label>
      )}
    </Field>
  );
}
