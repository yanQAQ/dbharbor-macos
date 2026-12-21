/** 一项凭据在表单里的状态：`value` 是这次填的值，`clear` 表示保存时清除已存的那一项。 */
export interface SecretDraft {
  value: string;
  clear: boolean;
}

export const emptySecret = (): SecretDraft => ({ value: "", clear: false });
