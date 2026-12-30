import { useCallback, useEffect, useState } from "react";
import {
  AlertTriangleIcon,
  CheckCircle2Icon,
  CloudIcon,
  DownloadIcon,
  PencilIcon,
  PlusIcon,
  RefreshCwIcon,
  ServerIcon,
  TerminalIcon,
  Trash2Icon,
  XCircleIcon,
} from "lucide-react";
import { Button } from "@/components/ui/button.js";
import { Input } from "@/components/ui/input.js";
import { Switch } from "@/components/ui/switch.js";
import { toast } from "@/components/ui/toast.js";
import { cn } from "@/components/lib/utils.js";
import {
  useRemoteDevicesStore,
  type RustDeviceRecord,
  type RustDeviceTransport,
} from "@/store/remoteDevicesStore.js";

function formatAddress(d: RustDeviceRecord): string {
  if (d.transport === "ssh") {
    return `${d.user ? `${d.user}@` : ""}${d.host}:${d.port}`;
  }
  return d.host;
}

export function RemoteDevicesRustPanel() {
  const loaded = useRemoteDevicesStore((s) => s.loaded);
  const busyId = useRemoteDevicesStore((s) => s.busyId);
  const autoReconnect = useRemoteDevicesStore((s) => s.autoReconnect);
  const devices = useRemoteDevicesStore((s) => s.devices);
  const activeCloudDeviceId = useRemoteDevicesStore((s) => s.activeCloudDeviceId);
  const fetchDevices = useRemoteDevicesStore((s) => s.fetchDevices);
  const upsertDevice = useRemoteDevicesStore((s) => s.upsertDevice);
  const connectDevice = useRemoteDevicesStore((s) => s.connectDevice);
  const installCli = useRemoteDevicesStore((s) => s.installCli);
  const disconnectDevice = useRemoteDevicesStore((s) => s.disconnectDevice);
  const deleteDevice = useRemoteDevicesStore((s) => s.deleteDevice);
  const setAutoReconnect = useRemoteDevicesStore((s) => s.setAutoReconnect);
  const setActiveCloudDevice = useRemoteDevicesStore((s) => s.setActiveCloudDevice);

  const [formOpen, setFormOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [transport, setTransport] = useState<RustDeviceTransport>("ssh");
  const [name, setName] = useState("");
  const [host, setHost] = useState("");
  const [port, setPort] = useState("22");
  const [user, setUser] = useState("root");
  const [identityFile, setIdentityFile] = useState("");
  const [defaultDir, setDefaultDir] = useState("/root");
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);

  useEffect(() => {
    if (!loaded) {
      void fetchDevices();
    }
  }, [fetchDevices, loaded]);

  const openNewForm = useCallback(() => {
    setEditingId(null);
    setTransport("ssh");
    setName("");
    setHost("");
    setPort("22");
    setUser("root");
    setIdentityFile("");
    setDefaultDir("/root");
    setFormError(null);
    setFormOpen(true);
  }, []);

  const openEditForm = useCallback((d: RustDeviceRecord) => {
    setEditingId(d.id);
    setTransport(d.transport);
    setName(d.name);
    setHost(d.host);
    setPort(String(d.port || 22));
    setUser(d.user || "");
    setIdentityFile(d.identity_file || "");
    setDefaultDir(d.default_dir || "");
    setFormError(null);
    setFormOpen(true);
  }, []);

  const handleSaveAndConnect = useCallback(async () => {
    const trimmedHost = host.trim();
    if (!trimmedHost) {
      setFormError("Укажите хост, IP, дистрибутив WSL или имя контейнера.");
      return;
    }
    const parsedPort = Math.min(65535, Math.max(1, Number.parseInt(port, 10) || 22));
    const displayName =
      name.trim() ||
      (transport === "ssh" && user.trim() ? `${trimmedHost} · ${user.trim()}` : trimmedHost);
    const id = editingId || `dev-${Date.now().toString(36)}`;
    setSubmitting(true);
    setFormError(null);
    try {
      await upsertDevice({
        id,
        name: displayName,
        transport,
        host: trimmedHost,
        port: parsedPort,
        user: user.trim(),
        identity_file: identityFile.trim(),
        default_dir: defaultDir.trim(),
      });
      setFormOpen(false);
      const probed = await connectDevice(id);
      if (probed?.status === "connected") {
        if (probed.cli_installed) {
          toast(`VPS «${probed.name}» в сети · CLI готов`);
        } else {
          toast(`VPS «${probed.name}» доступен, но требуется установка CLI`);
        }
      } else if (probed?.last_error) {
        toast(`Ошибка подключения к VPS: ${probed.last_error}`);
      }
    } catch (error) {
      setFormError(error instanceof Error ? error.message : String(error));
    } finally {
      setSubmitting(false);
    }
  }, [
    connectDevice,
    defaultDir,
    editingId,
    host,
    identityFile,
    name,
    port,
    transport,
    upsertDevice,
    user,
  ]);

  const handleInstallCli = useCallback(
    async (dev: RustDeviceRecord) => {
      const updated = await installCli(dev.id);
      if (updated?.cli_installed) {
        toast(`Установлен ${updated.cli_version || "zcode-remote"} на ${updated.name}`);
      } else {
        toast(updated?.last_error || "Не удалось установить удалённый CLI");
      }
    },
    [installCli],
  );

  const handleToggleCloudWork = useCallback(
    (dev: RustDeviceRecord) => {
      if (activeCloudDeviceId === dev.id) {
        setActiveCloudDevice(null);
        toast("Переключено обратно на локальный ПК");
      } else {
        setActiveCloudDevice(dev.id);
        toast(`Выбрана работа в облаке: ${dev.name}`);
      }
    },
    [activeCloudDeviceId, setActiveCloudDevice],
  );

  const failedCount = devices.filter((d) => d.status === "failed").length;
  const missingCliCount = devices.filter((d) => d.status === "connected" && !d.cli_installed).length;

  return (
    <div className="space-y-5 font-sans text-foreground">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <p className="text-ui-base text-foreground-subtle">
          Управление серверами VPS (SSH), дистрибутивами WSL и контейнерами Docker. Проверка статуса,
          установка CLI и переключение работы в облаке.
        </p>
        <div className="flex items-center gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void fetchDevices()}
            className="gap-1.5"
          >
            <RefreshCwIcon className="size-3.5" />
            Обновить
          </Button>
          <Button type="button" size="sm" onClick={openNewForm} className="gap-1.5">
            <PlusIcon className="size-3.5" />
            Новое подключение
          </Button>
        </div>
      </div>

      {failedCount > 0 ? (
        <div
          role="alert"
          className="flex items-start gap-2.5 rounded-xl border border-destructive/40 bg-destructive/10 px-3.5 py-2.5 text-ui-sm text-destructive"
        >
          <XCircleIcon className="mt-0.5 size-4 shrink-0" />
          <span>
            Не удаётся подключиться к {failedCount} VPS. Проверьте доступность хоста, порт и SSH-ключ,
            затем нажмите «Повторить».
          </span>
        </div>
      ) : null}

      {missingCliCount > 0 ? (
        <div
          role="status"
          className="flex items-start gap-2.5 rounded-xl border border-amber-500/40 bg-amber-500/10 px-3.5 py-2.5 text-ui-sm text-amber-700 dark:text-amber-300"
        >
          <AlertTriangleIcon className="mt-0.5 size-4 shrink-0" />
          <span>
            На {missingCliCount} подключённом VPS не установлен удалённый CLI (zcode-remote). Нажмите
            «Установить CLI», чтобы включить работу в облаке с главной страницы.
          </span>
        </div>
      ) : null}

      {formOpen ? (
        <div className="space-y-4 rounded-xl border border-border bg-surface p-4 shadow-sm">
          <div className="flex items-center justify-between gap-2">
            <h3 className="text-ui-lg font-semibold text-foreground">
              {editingId ? "Изменить подключение" : "Новое удалённое подключение"}
            </h3>
            <div className="inline-flex rounded-lg border border-border bg-background/70 p-0.5">
              {(["ssh", "wsl", "docker"] as const).map((t) => (
                <button
                  key={t}
                  type="button"
                  onClick={() => setTransport(t)}
                  className={cn(
                    "rounded-md px-2.5 py-1 text-ui-xs font-medium uppercase transition-colors",
                    transport === t
                      ? "bg-foreground text-background"
                      : "text-foreground-subtle hover:text-foreground",
                  )}
                >
                  {t}
                </button>
              ))}
            </div>
          </div>

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div className="space-y-1 sm:col-span-2">
              <label className="text-ui-xs font-medium text-foreground-subtle">
                {transport === "ssh"
                  ? "Хост или IP"
                  : transport === "wsl"
                    ? "Дистрибутив WSL"
                    : "Имя или ID контейнера"}
              </label>
              <Input
                value={host}
                onChange={(e) => setHost(e.target.value)}
                placeholder={
                  transport === "ssh"
                    ? "142.132.220.240"
                    : transport === "wsl"
                      ? "Ubuntu"
                      : "my-container"
                }
                className="h-9 text-ui-base"
              />
            </div>
            {transport === "ssh" ? (
              <div className="space-y-1">
                <label className="text-ui-xs font-medium text-foreground-subtle">Порт</label>
                <Input
                  type="number"
                  value={port}
                  onChange={(e) => setPort(e.target.value)}
                  placeholder="22"
                  className="h-9 text-ui-base"
                />
              </div>
            ) : null}
          </div>

          {transport === "ssh" ? (
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <label className="text-ui-xs font-medium text-foreground-subtle">
                  Пользователь SSH
                </label>
                <Input
                  value={user}
                  onChange={(e) => setUser(e.target.value)}
                  placeholder="root"
                  className="h-9 text-ui-base"
                />
              </div>
              <div className="space-y-1">
                <label className="text-ui-xs font-medium text-foreground-subtle">
                  Путь к закрытому ключу (опционально)
                </label>
                <Input
                  value={identityFile}
                  onChange={(e) => setIdentityFile(e.target.value)}
                  placeholder="C:\Users\...\id_ed25519"
                  className="h-9 font-mono text-ui-sm"
                />
              </div>
            </div>
          ) : null}

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div className="space-y-1">
              <label className="text-ui-xs font-medium text-foreground-subtle">
                Название подключения
              </label>
              <Input
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="Например: VPS Germany · root"
                className="h-9 text-ui-base"
              />
            </div>
            <div className="space-y-1">
              <label className="text-ui-xs font-medium text-foreground-subtle">
                Рабочий каталог на сервере
              </label>
              <Input
                value={defaultDir}
                onChange={(e) => setDefaultDir(e.target.value)}
                placeholder="/root"
                className="h-9 font-mono text-ui-sm"
              />
            </div>
          </div>

          {formError ? <p className="text-ui-sm text-destructive">{formError}</p> : null}

          <div className="flex justify-end gap-2 pt-1">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={submitting}
              onClick={() => setFormOpen(false)}
            >
              Отмена
            </Button>
            <Button
              type="button"
              size="sm"
              disabled={submitting}
              onClick={() => void handleSaveAndConnect()}
            >
              {submitting ? "Проверка VPS..." : "Сохранить и проверить"}
            </Button>
          </div>
        </div>
      ) : null}

      <div className="space-y-3">
        <div className="flex items-center gap-2 text-ui-base font-semibold">
          <span>Устройства</span>
          <span className="text-ui-xs font-normal text-foreground-subtle">{devices.length}</span>
        </div>

        {devices.length === 0 ? (
          <div className="rounded-xl border border-dashed border-border bg-surface/40 p-6 text-center text-ui-base text-foreground-subtle">
            Нет добавленных VPS. Нажмите «Новое подключение», чтобы проверить сервер и установить
            удалённый CLI.
          </div>
        ) : (
          devices.map((dev) => {
            const isBusy = busyId === dev.id;
            const isConnected = dev.status === "connected";
            const isFailed = dev.status === "failed";
            const cliReady = isConnected && Boolean(dev.cli_installed);
            const needsCli = isConnected && !dev.cli_installed;
            const isCloudSelected = activeCloudDeviceId === dev.id;

            return (
              <article
                key={dev.id}
                className={cn(
                  "space-y-3 rounded-xl border bg-surface/80 p-4 transition-colors",
                  isCloudSelected ? "border-emerald-500/60" : "border-border",
                )}
              >
                <div className="flex flex-wrap items-center gap-2.5">
                  <div className="flex size-9 shrink-0 items-center justify-center rounded-lg bg-muted text-foreground-subtle">
                    <ServerIcon className="size-4" />
                  </div>
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="truncate text-ui-base font-semibold text-foreground">
                        {dev.name}
                      </span>
                      {cliReady ? (
                        <span className="inline-flex items-center gap-1 rounded-md border border-emerald-500/40 bg-emerald-500/12 px-2 py-0.5 text-ui-xs font-medium text-emerald-700 dark:text-emerald-300">
                          <CheckCircle2Icon className="size-3" />
                          В сети · CLI готов
                        </span>
                      ) : needsCli ? (
                        <span className="inline-flex items-center gap-1 rounded-md border border-amber-500/45 bg-amber-500/12 px-2 py-0.5 text-ui-xs font-medium text-amber-700 dark:text-amber-300">
                          <AlertTriangleIcon className="size-3" />
                          Требуется установка CLI
                        </span>
                      ) : isFailed ? (
                        <span className="inline-flex items-center gap-1 rounded-md border border-destructive/45 bg-destructive/12 px-2 py-0.5 text-ui-xs font-medium text-destructive">
                          <XCircleIcon className="size-3" />
                          Ошибка подключения
                        </span>
                      ) : (
                        <span className="inline-flex items-center gap-1 rounded-md border border-border bg-muted/60 px-2 py-0.5 text-ui-xs font-medium text-foreground-subtle">
                          Не в сети
                        </span>
                      )}
                    </div>
                    <div className="mt-1 flex flex-wrap items-center gap-2 text-ui-xs text-foreground-subtle">
                      <span className="rounded border border-sky-500/35 bg-sky-500/10 px-1.5 py-0.5 font-medium uppercase text-sky-700 dark:text-sky-300">
                        {dev.transport}
                      </span>
                      <code className="font-mono">{formatAddress(dev)}</code>
                      {dev.cli_version ? (
                        <span className="inline-flex items-center gap-1 font-mono text-emerald-700 dark:text-emerald-300">
                          <TerminalIcon className="size-3" />
                          {dev.cli_version}
                        </span>
                      ) : null}
                      {dev.remote_info ? <span>· {dev.remote_info}</span> : null}
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    {cliReady ? (
                      <Button
                        type="button"
                        size="sm"
                        variant={isCloudSelected ? "default" : "outline"}
                        disabled={isBusy}
                        onClick={() => handleToggleCloudWork(dev)}
                        className="gap-1.5"
                      >
                        <CloudIcon className="size-3.5" />
                        {isCloudSelected ? "Активно в облаке" : "Работать в облаке"}
                      </Button>
                    ) : null}
                    {needsCli ? (
                      <Button
                        type="button"
                        size="sm"
                        disabled={isBusy}
                        onClick={() => void handleInstallCli(dev)}
                        className="gap-1.5"
                      >
                        <DownloadIcon className="size-3.5" />
                        {isBusy ? "Установка CLI..." : "Установить CLI"}
                      </Button>
                    ) : null}
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      disabled={isBusy}
                      onClick={() =>
                        void (isConnected ? disconnectDevice(dev.id) : connectDevice(dev.id))
                      }
                    >
                      {isBusy
                        ? "Проверка..."
                        : isConnected
                          ? "Отключить"
                          : isFailed
                            ? "Повторить"
                            : "Проверить VPS"}
                    </Button>
                    {cliReady ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        disabled={isBusy}
                        title="Переустановить удалённый CLI"
                        onClick={() => void handleInstallCli(dev)}
                      >
                        <DownloadIcon className="size-3.5" />
                      </Button>
                    ) : null}
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      disabled={isBusy}
                      onClick={() => openEditForm(dev)}
                    >
                      <PencilIcon className="size-3.5" />
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      disabled={isBusy}
                      onClick={() => void deleteDevice(dev.id)}
                      className="text-foreground-subtle hover:text-destructive"
                    >
                      <Trash2Icon className="size-3.5" />
                    </Button>
                  </div>
                </div>

                {isFailed && dev.last_error ? (
                  <div className="rounded-lg border border-destructive/35 bg-destructive/10 px-3 py-2 text-ui-sm text-destructive">
                    <div className="font-medium">VPS недоступен или вернул ошибку</div>
                    <div className="mt-0.5 font-mono text-ui-xs opacity-90">{dev.last_error}</div>
                  </div>
                ) : null}

                {needsCli ? (
                  <div className="rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-ui-sm text-amber-800 dark:text-amber-200">
                    Сервер доступен по SSH, но удалённый CLI <code>zcode-remote</code> ещё не установлен.
                    Нажмите «Установить CLI» — установка займёт пару секунд.
                  </div>
                ) : null}

                {dev.logs.length > 0 ? (
                  <details open={isFailed} className="border-t border-border pt-2.5 text-ui-xs">
                    <summary className="cursor-pointer select-none font-medium text-foreground-subtle hover:text-foreground">
                      Показать последние логи ({dev.logs.length})
                    </summary>
                    <div className="mt-2 space-y-0.5 rounded-lg bg-background/80 p-2.5 font-mono text-ui-xs text-foreground-subtle">
                      {dev.logs.slice(-8).map((line, idx) => (
                        <div
                          key={idx}
                          className={cn(
                            "break-all",
                            line.includes("failed") || line.includes("ECONN") || line.includes("timed out")
                              ? "text-destructive"
                              : line.includes("CLI installed") || line.includes("Connected")
                                ? "text-emerald-700 dark:text-emerald-300"
                                : "",
                          )}
                        >
                          {line}
                        </div>
                      ))}
                    </div>
                  </details>
                ) : null}
              </article>
            );
          })
        )}
      </div>

      <div className="flex items-center justify-between gap-4 rounded-xl border border-border bg-surface/60 px-4 py-3">
        <div className="space-y-0.5">
          <div className="text-ui-base font-medium text-foreground">
            Переподключаться автоматически при запуске
          </div>
          <p className="text-ui-xs text-foreground-subtle">
            При запуске ZCode автоматически проверяет доступность сохранённых VPS и статус CLI.
          </p>
        </div>
        <Switch
          checked={autoReconnect}
          onCheckedChange={(checked) => void setAutoReconnect(checked)}
        />
      </div>
    </div>
  );
}
