import {
  Database,
  SquareTerminal,
  History,
  PanelsTopLeft,
  Sparkles,
  Settings,
  type HarborIcon,
} from "@/components/ui/icons";

export type ViewId = "home" | "connections" | "editor" | "ai" | "history" | "settings";

export interface NavItem {
  readonly id: ViewId;
  /** ⌘ + 该数字即可切换到此视图 */
  readonly shortcut: string;
  readonly icon: HarborIcon;
}

export const NAV_ITEMS: readonly NavItem[] = [
  {
    id: "home",
    shortcut: "1",
    icon: PanelsTopLeft,
  },
  {
    id: "connections",
    shortcut: "2",
    icon: Database,
  },
  {
    id: "editor",
    shortcut: "3",
    icon: SquareTerminal,
  },
  {
    id: "ai",
    shortcut: "4",
    icon: Sparkles,
  },
  {
    id: "history",
    shortcut: "5",
    icon: History,
  },
  {
    id: "settings",
    shortcut: "6",
    icon: Settings,
  },
];
