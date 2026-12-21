import { useCallback } from "react";
import { translate, type Translator } from "./i18n";
import { useUiStore } from "@/stores/ui";

export function useTranslate(): Translator {
  const locale = useUiStore((state) => state.locale);
  return useCallback((key, values) => translate(locale, key, values), [locale]);
}

/** For stores and async callbacks that run outside React. */
export const currentTranslation: Translator = (key, values) =>
  translate(useUiStore.getState().locale, key, values);
