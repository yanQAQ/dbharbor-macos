import { shortcuts } from "@/lib/platform";
import { useState } from "react";
import {
  ArrowUpRight,
  ChevronRight,
  History,
  Keyboard,
  LoaderCircle,
  LockKeyhole,
  Plus,
  Sparkles,
  SquareTerminal,
  Star,
} from "@/components/ui/icons";
import { DataCore } from "./DataCore";
import { useRefreshEffect } from "@/app/events";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { EngineMark } from "@/features/connections/EngineMark";
import { useOpenConnection } from "@/features/connections/access";
import { CONNECTION_KIND_LABEL } from "@/features/connections/colors";
import { connectionSummary } from "@/features/connections/summary";
import { errorMessage } from "@/lib/error";
import { translate, type MessageKey } from "@/lib/i18n";
import type { ConnectionConfig, ConnectionKind } from "@/lib/types";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";

export function HomeView() {
  const { navigate, setHelpOpen, locale, showCatalog } = useUiStore();
  const t = (key: MessageKey) => translate(locale, key);
  const openNew = useConnectionFormStore((s) => s.openNew);
  const { connections, loaded, error, load, save } = useConnectionsStore();
  const tabs = useWorkspaceStore((s) => s.tabs);
  const { open, opening } = useOpenConnection();
  const [starred, setStarred] = useState(false);
  const [saving, setSaving] = useState(false);
  const visible = starred ? connections.filter((c) => c.favorite) : connections;
  useRefreshEffect(load);

  const toggleFavorite = async (connection: ConnectionConfig) => {
    if (saving) return;
    setSaving(true);
    // 只改收藏标记，省略凭据以保留钥匙串内的值。
    try {
      await save({ ...connection, favorite: !connection.favorite });
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setSaving(false);
    }
  };

  const tools = [
    {
      icon: Sparkles,
      label: t("nav.ai"),
      shortcut: shortcuts.label("4"),
      desc: t("home.assist"),
      action: () => navigate("ai"),
    },
    {
      icon: History,
      shortcut: shortcuts.label("5"),
      label: t("nav.history"),
      desc: t("home.restore"),
      action: () => navigate("history"),
    },
    {
      icon: Keyboard,
      shortcut: "?",
      label: t("nav.help"),
      desc: t("home.commands"),
      action: () => setHelpOpen(true),
    },
  ];
  return (
    <div className="home-scroll h-full overflow-y-auto">
      <div className="dashboard" data-has-connections={connections.length > 0}>
        <section className="harbor-scene">
          <DataCore />
          <div className="scene-copy">
            <h1>
              DBHarbor<span aria-hidden="true">_</span>
            </h1>
            <p>{t("home.subtitle")}</p>
            <div className="flex flex-wrap gap-2.5">
              <Button variant="primary" onClick={() => openNew()}>
                <Plus size={16} />
                {t("nav.new")}
              </Button>
              <Button onClick={() => navigate("editor")}>
                <SquareTerminal size={16} />
                {t("nav.editor")}
              </Button>
            </div>
          </div>
        </section>
        <div className="dashboard-sections">
          <section className="connection-section">
            <header className="dashboard-heading">
              <h2>{connections.length > 0 ? t("home.mine") : t("home.create")}</h2>
              {connections.length > 0 && (
                <>
                  <span className="count">{connections.length}</span>
                  <div className="filter-switch">
                    <button aria-pressed={!starred} onClick={() => setStarred(false)}>
                      {t("home.all")}
                    </button>
                    <button aria-pressed={starred} onClick={() => setStarred(true)}>
                      {t("home.starred")}
                    </button>
                  </div>
                  <button className="link-action ml-auto" onClick={showCatalog}>
                    {visible.length > 6 ? t("home.more") : t("nav.manage")}
                    <ChevronRight size={14} />
                  </button>
                </>
              )}
            </header>
            {error && (
              <Alert
                action={
                  <Button size="sm" onClick={() => void load()}>
                    {t("home.retry")}
                  </Button>
                }
              >
                {error}
              </Alert>
            )}
            {!loaded ? (
              <p className="dashboard-hint">{t("home.loading")}</p>
            ) : connections.length === 0 ? (
              !error && (
                <>
                  <p className="dashboard-hint">{t("home.empty")}</p>
                  <div className="connection-grid engine-grid">
                    {(Object.keys(CONNECTION_KIND_LABEL) as ConnectionKind[]).map((kind) => (
                      <button
                        key={kind}
                        className="connection-tile engine-entry"
                        onClick={() => openNew(kind)}
                      >
                        <EngineMark kind={kind} />
                        <strong>{CONNECTION_KIND_LABEL[kind]}</strong>
                        <ArrowUpRight size={14} />
                      </button>
                    ))}
                  </div>
                </>
              )
            ) : visible.length === 0 ? (
              <p className="dashboard-hint">{t("home.none")}</p>
            ) : (
              <div className="connection-grid saved-connections">
                {visible.slice(0, 6).map((c) => {
                  const connected = tabs.some((tab) => tab.connectionId === c.id);
                  const summary = connectionSummary(c);
                  const pin = t(c.favorite ? "home.unpin" : "home.pin");
                  return (
                    <article className="connection-tile group" key={c.id}>
                      <button
                        type="button"
                        disabled={!!opening}
                        className="connection-main"
                        data-home-connection={c.id}
                        title={summary}
                        aria-label={t("home.launch") + " " + c.name}
                        onClick={() => void open(c.id)}
                      >
                        <EngineMark kind={c.kind} />
                        <span className="min-w-0 flex-1 text-left">
                          <strong className="block truncate">{c.name}</strong>
                          <span className="mt-1 flex items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400">
                            {CONNECTION_KIND_LABEL[c.kind]}
                            {c.readOnly && (
                              <LockKeyhole size={12} aria-label={t("home.readonly")} />
                            )}
                            {connected && (
                              <span className="inline-flex items-center gap-1 text-emerald-700 dark:text-emerald-400">
                                <i className="size-1.5 rounded-full bg-emerald-500" />
                                {t("home.connected")}
                              </span>
                            )}
                            {opening === c.id && (
                              <LoaderCircle size={12} className="animate-spin" />
                            )}
                          </span>
                        </span>
                        <span className="endpoint">
                          <span className="truncate">{summary}</span>
                          <ArrowUpRight
                            className="shrink-0 opacity-0 group-focus-within:opacity-100 group-hover:opacity-100"
                            size={14}
                          />
                        </span>
                      </button>
                      <button
                        type="button"
                        title={pin}
                        disabled={saving}
                        aria-label={pin + " " + c.name}
                        aria-pressed={c.favorite}
                        onClick={() => void toggleFavorite(c)}
                        className="pin"
                      >
                        <Star size={15} solid={c.favorite} />
                      </button>
                    </article>
                  );
                })}
              </div>
            )}
          </section>
          <section className="tool-section">
            <header className="dashboard-heading">
              <h2>{t("home.tools")}</h2>
            </header>
            <div className="tool-list">
              {tools.map(({ icon: Icon, label, desc, shortcut, action }) => (
                <button key={label} onClick={action}>
                  <i>
                    <Icon size={20} />
                  </i>
                  <span>
                    <strong>{label}</strong>
                    <small>{desc}</small>
                  </span>
                  <kbd>{shortcut}</kbd>
                </button>
              ))}
            </div>
          </section>
        </div>
      </div>
    </div>
  );
}
