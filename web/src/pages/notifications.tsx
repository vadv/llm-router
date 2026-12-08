import { useEffect, useMemo, useState } from "react";
import {
  Alert,
  Badge,
  Button,
  Checkbox,
  Group,
  Stack,
  Switch,
  Table,
  Text,
  ThemeIcon,
} from "@mantine/core";
import {
  IconBell,
  IconBellOff,
  IconDeviceMobile,
  IconSend,
  IconTrash,
} from "@tabler/icons-react";
import { api, type PushSubscription } from "../api";
import { PageHeader, RelTime } from "../components/ui";
import { usePoll } from "../hooks";

/// Where the router keeps this browser's registration id: the API hides
/// endpoints, so the page remembers which row is its own.
const STORED = "llm-router.push";

type Stored = { endpoint: string; id: string };

function stored(): Stored | null {
  try {
    return JSON.parse(localStorage.getItem(STORED) ?? "null");
  } catch {
    return null;
  }
}

function remember(value: Stored | null) {
  if (value) localStorage.setItem(STORED, JSON.stringify(value));
  else localStorage.removeItem(STORED);
}

function urlBase64ToUint8Array(base64: string): Uint8Array {
  const padding = "=".repeat((4 - (base64.length % 4)) % 4);
  const raw = atob((base64 + padding).replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(raw, (c) => c.charCodeAt(0));
}

function browserLabel(): string {
  const ua = navigator.userAgent;
  const device = /iPhone|iPad/.test(ua)
    ? "iOS"
    : /Android/.test(ua)
      ? "Android"
      : /Mac/.test(ua)
        ? "macOS"
        : /Win/.test(ua)
          ? "Windows"
          : "desktop";
  const browser = /Firefox\//.test(ua)
    ? "Firefox"
    : /Edg\//.test(ua)
      ? "Edge"
      : /Chrome\//.test(ua)
        ? "Chrome"
        : /Safari\//.test(ua)
          ? "Safari"
          : "browser";
  return `${device} ${browser}`;
}

/// A browser guide, derived from its own capabilities: the page must show
/// the path instead of making the owner search the web for it.
export function guide(
  opts: {
    isSecure: boolean;
    hasServiceWorker: boolean;
    hasPushManager: boolean;
    permission: string;
    standalone: boolean;
    userAgent: string;
  },
): string[] {
  const ios = /iPhone|iPad/.test(opts.userAgent) || /Mac/.test(opts.userAgent) && "ontouchend" in globalThis;
  const out: string[] = [];
  if (!opts.isSecure) {
    out.push(
      "Open the dashboard over its https URL. Web Push is only available in a secure context; the LAN http address cannot subscribe.",
    );
    return out;
  }
  if (ios && !opts.standalone) {
    out.push(
      "On iPhone/iPad: tap Share → Add to Home Screen, then open the installed icon and return here. Push needs the installed app.",
    );
  }
  if (!opts.hasServiceWorker || !opts.hasPushManager) {
    out.push(
      "This browser has no Push API. Use Safari 16.4+ (iOS Home Screen app), macOS Safari 16.1+, Chrome desktop, or Chrome on Android.",
    );
  }
  if (opts.permission === "denied") {
    if (ios || /Safari\//.test(opts.userAgent) && !/Chrome\//.test(opts.userAgent)) {
      out.push(
        "Notifications are blocked for this app. On iPhone: Settings → Notifications → llm-router → Allow Notifications. Then press Enable again.",
      );
    } else if (/Android/.test(opts.userAgent)) {
      out.push(
        "Chrome has blocked or hidden the prompt. Open the padlock → Site settings → Notifications → Allow (or long-press the app icon → App info → Notifications). Then press Enable again.",
      );
    } else {
      out.push(
        "Notifications are blocked. Open the padlock/site settings → Notifications → Allow, then press Enable again.",
      );
    }
  }
  if (opts.standalone || (opts.hasPushManager && opts.permission === "granted")) {
    out.push(
      "Chrome on Android receives pushes with the browser closed; desktop Chrome needs the browser running (in the background is fine). iOS delivers through APNs, the installed app may stay closed.",
    );
  }
  return out;
}

type Capability = { name: string; ok: boolean; detail: string };

export function NotificationsPage() {
  const info = usePoll(api.push, []);
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [events, setEvents] = useState<string[] | null>(null);
  const [permission, setPermission] = useState(
    typeof Notification === "undefined" ? "unsupported" : Notification.permission,
  );
  const [subscription, setSubscription] = useState<PushSubscription | null>(null);
  const [progress, setProgress] = useState("");

  useEffect(() => {
    let live = true;
    (async () => {
      if (!("serviceWorker" in navigator) || !("PushManager" in window)) return;
      try {
        const reg = await navigator.serviceWorker.ready;
        const sub = await reg.pushManager.getSubscription();
        if (!live) return;
        setSubscription(
          sub ? (info.data?.subscriptions.find((s) => s.id === stored()?.id) ?? null) : null,
        );
        if (sub && !stored()) {
          // The row exists but this browser forgot which one: keep honest,
          // ask the owner to clean up the stale row.
          setError("This browser is subscribed but its registration id is lost; remove the stale row below after re-enabling.");
        }
      } catch {
        // No worker or no subscription yet: the panel below says so.
      }
    })();
    return () => {
      live = false;
    };
  }, [info.data]);

  const capabilities = useMemo<Capability[]>(() => {
    const standalone =
      window.matchMedia?.("(display-mode: standalone)").matches ||
      (navigator as { standalone?: boolean }).standalone === true;
    return [
      {
        name: "Secure origin (https)",
        ok: window.isSecureContext,
        detail: window.isSecureContext
          ? "Web Push requires https."
          : "Open the dashboard over https; push is unavailable on plain http.",
      },
      {
        name: "Service worker",
        ok: "serviceWorker" in navigator,
        detail: "Registered from /sw.js when the page loads.",
      },
      {
        name: "Push API",
        ok: "PushManager" in window,
        detail:
          "PushManager" in window
            ? "The browser can subscribe to pushes."
            : "This browser has no Push API (iOS Safari needs a Home Screen app).",
      },
      {
        name: "Notifications permission",
        ok: permission === "granted",
        detail:
          permission === "granted"
            ? "Granted."
            : permission === "denied"
              ? "Denied in the browser settings; reset it there first."
              : "Asked when you press Enable.",
      },
      {
        name: "Installed app (iOS only)",
        ok: standalone,
        detail: standalone
          ? "Running as an installed web app."
          : "On iPhone/iPad: Share → Add to Home Screen, open that icon, then enable here.",
      },
    ];
  }, [permission]);

  const thisBrowser = subscription;
  const chosen = events ?? thisBrowser?.events ?? info.data?.default_events ?? [];

  async function enable() {
    setBusy("enable");
    setError("");
    setProgress("1/4 — register the service worker…");
    try {
      const push = info.data;
      if (!push) throw new Error("the router has not answered yet");
      const reg = await navigator.serviceWorker.register("/sw.js");
      const ready = await navigator.serviceWorker.ready;
      setProgress("2/4 — request notification permission…");
      const existing = await ready.pushManager.getSubscription();
      const sub =
        existing ??
        (await ready.pushManager.subscribe({
          userVisibleOnly: true,
          applicationServerKey: urlBase64ToUint8Array(push.vapid_public_key) as BufferSource,
        }));
      setPermission(Notification.permission);
      setProgress("3/4 — register this browser with the router…");
      const created = await api.pushSubscribe({
        endpoint: sub.endpoint,
        keys: {
          p256dh: btoa(String.fromCharCode(...new Uint8Array(sub.getKey("p256dh")!)))
            .replace(/\+/g, "-")
            .replace(/\//g, "_")
            .replace(/=+$/, ""),
          auth: btoa(String.fromCharCode(...new Uint8Array(sub.getKey("auth")!)))
            .replace(/\+/g, "-")
            .replace(/\//g, "_")
            .replace(/=+$/, ""),
        },
        label: browserLabel(),
        events: chosen,
      });
      remember({ endpoint: sub.endpoint, id: created.id });
      setProgress("4/4 — done; press Send test push to check delivery.");
      await reg.update();
      info.reload();
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      setError(`${message}. If nothing happened, look at the guide above for this browser.`);
    } finally {
      setProgress("");
      setBusy("");
    }
  }

  async function disable() {
    setBusy("disable");
    setError("");
    try {
      const ready = await navigator.serviceWorker.ready;
      const sub = await ready.pushManager.getSubscription();
      if (sub) await sub.unsubscribe();
      const mine = stored();
      if (mine) await api.pushDelete(mine.id);
      remember(null);
      setSubscription(null);
      info.reload();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy("");
    }
  }

  async function saveEvents(next: string[]) {
    setEvents(next);
    const mine = stored();
    if (mine) await api.pushUpdate(mine.id, { events: next });
    info.reload();
  }

  async function toggle(sub: PushSubscription, enabled: boolean) {
    await api.pushUpdate(sub.id, { enabled });
    info.reload();
  }

  async function remove(sub: PushSubscription) {
    await api.pushDelete(sub.id);
    if (stored()?.id === sub.id) remember(null);
    info.reload();
  }

  async function test(sub: PushSubscription) {
    setBusy(`test-${sub.id}`);
    setError("");
    try {
      await api.pushTest(sub.id);
      // Delivery is asynchronous: the push service may accept a moment
      // later, and a visible confirmation belongs on the page.
      for (let attempt = 0; attempt < 10; attempt++) {
        await new Promise((r) => setTimeout(r, 600));
        const fresh = await api.push();
        const row = fresh.subscriptions.find((s) => s.id === sub.id);
        if (row?.last_error) {
          setError(`Push service rejected the message: ${row.last_error}`);
          break;
        }
        if (row?.last_accepted_at && row.last_accepted_at >= Math.floor(Date.now() / 1000) - 60) {
          setError("");
          break;
        }
      }
      info.reload();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy("");
    }
  }

  return (
    <>
      <PageHeader
        title="Notifications"
        description="Balance and router alerts as push notifications, per browser. Amounts stay out of the notification text unless the router is configured to include them."
      />
      <Stack gap="md">
        {error && (
          <Alert color="red" onClose={() => setError("")}>
            {error}
          </Alert>
        )}

        <section>
          <Text size="sm" c="dimmed" mb="sm" component="ol" style={{ paddingLeft: 20 }}>
            {guide({
              isSecure: window.isSecureContext,
              hasServiceWorker: "serviceWorker" in navigator,
              hasPushManager: "PushManager" in window,
              permission,
              standalone:
                window.matchMedia?.("(display-mode: standalone)").matches ||
                (navigator as { standalone?: boolean }).standalone === true,
              userAgent: navigator.userAgent,
            }).map((line) => (
              <li key={line} style={{ marginBottom: 6 }}>
                {line}
              </li>
            ))}
          </Text>
          <Group justify="space-between" mb="xs">
            <Text fw={600}>This browser</Text>
            {thisBrowser ? (
              <Button
                variant="light"
                color="red"
                leftSection={<IconBellOff size={16} />}
                loading={busy === "disable"}
                onClick={disable}
              >
                Disable notifications
              </Button>
            ) : (
              <Button
                leftSection={<IconBell size={16} />}
                loading={busy === "enable"}
                onClick={enable}
              >
                Enable notifications
              </Button>
            )}
          </Group>
          {progress && (
            <Text size="sm" c="blue" mt="xs">
              {progress}
            </Text>
          )}
          <Stack gap={6} mt="xs">
            {capabilities.map((cap) => (
              <Group key={cap.name} gap="sm" wrap="nowrap">
                <ThemeIcon variant="light" color={cap.ok ? "teal" : "gray"} size="sm">
                  {cap.ok ? "✓" : "—"}
                </ThemeIcon>
                <Text size="sm" fw={500} style={{ minWidth: 220 }}>
                  {cap.name}
                </Text>
                <Text size="sm" c="dimmed">
                  {cap.detail}
                </Text>
              </Group>
            ))}
          </Stack>
          {thisBrowser && (
            <Group mt="sm">
              <Badge color="teal" leftSection={<IconDeviceMobile size={12} />}>
                {thisBrowser.label || browserLabel()}
              </Badge>
              <Text size="sm" c="dimmed">
                {thisBrowser.last_accepted_at
                  ? <>Last accepted by the push service <RelTime unix={thisBrowser.last_accepted_at} /></>
                  : "No push accepted yet"}
                {thisBrowser.last_error ? ` · ${thisBrowser.last_error}` : ""}
              </Text>
              <Button
                size="xs"
                variant="light"
                leftSection={<IconSend size={14} />}
                loading={busy === `test-${thisBrowser.id}`}
                onClick={() => test(thisBrowser)}
              >
                Send test push
              </Button>
            </Group>
          )}
        </section>

        <section>
          <Text fw={600} mb="xs">
            Events this browser hears
          </Text>
          <Text size="sm" c="dimmed" mb="sm">
            Each browser picks its own: only critical ones on the phone, everything on the
            desktop. Alerts arrive on change — a falling meter repeats its alert as it keeps
            falling, not on a timer.
          </Text>
          <Stack gap={8}>
            {(info.data?.events ?? []).map((event) => (
              <Checkbox
                key={event.id}
                checked={chosen.includes(event.id)}
                label={
                  <Group gap="xs">
                    <Text size="sm" ff="monospace">
                      {event.id}
                    </Text>
                    <Badge
                      size="xs"
                      variant="outline"
                      color={
                        event.severity === "critical"
                          ? "red"
                          : event.severity === "warning"
                            ? "yellow"
                            : "gray"
                      }
                    >
                      {event.severity}
                    </Badge>
                    <Text size="sm" c="dimmed">
                      {event.description}
                    </Text>
                  </Group>
                }
                onChange={(e) =>
                  saveEvents(
                    e.currentTarget.checked
                      ? [...chosen, event.id]
                      : chosen.filter((id) => id !== event.id),
                  )
                }
              />
            ))}
          </Stack>
        </section>

        <section>
          <Text fw={600} mb="xs">
            Registered browsers
          </Text>
          {info.data?.subscriptions.length ? (
            <Table striped highlightOnHover>
              <Table.Thead>
                <Table.Tr>
                  <Table.Th>Browser</Table.Th>
                  <Table.Th>Registered by</Table.Th>
                  <Table.Th>Accepted</Table.Th>
                  <Table.Th>Events</Table.Th>
                  <Table.Th>Enabled</Table.Th>
                  <Table.Th />
                </Table.Tr>
              </Table.Thead>
              <Table.Tbody>
                {info.data.subscriptions.map((sub) => (
                  <Table.Tr key={sub.id}>
                    <Table.Td>
                      <Text size="sm">{sub.label || sub.id}</Text>
                      {sub.last_error && (
                        <Text size="xs" c="red">
                          {sub.last_error}
                        </Text>
                      )}
                    </Table.Td>
                    <Table.Td>
                      <Text size="sm" c="dimmed">
                        {sub.key_alias || "—"}
                      </Text>
                    </Table.Td>
                    <Table.Td>
                      <Text size="sm" c="dimmed">
                        {sub.last_accepted_at ? <RelTime unix={sub.last_accepted_at} /> : "never"}
                      </Text>
                    </Table.Td>
                    <Table.Td>
                      <Text size="sm" c="dimmed">
                        {sub.events.length}
                      </Text>
                    </Table.Td>
                    <Table.Td>
                      <Switch
                        checked={sub.enabled}
                        onChange={(e) => toggle(sub, e.currentTarget.checked)}
                        aria-label={`Enable notifications for ${sub.label || sub.id}`}
                      />
                    </Table.Td>
                    <Table.Td>
                      <Group gap="xs" justify="flex-end" wrap="nowrap">
                        <Button
                          size="xs"
                          variant="subtle"
                          leftSection={<IconSend size={13} />}
                          loading={busy === `test-${sub.id}`}
                          onClick={() => test(sub)}
                        >
                          Test
                        </Button>
                        <Button
                          size="xs"
                          variant="subtle"
                          color="red"
                          leftSection={<IconTrash size={13} />}
                          onClick={() => remove(sub)}
                        >
                          Remove
                        </Button>
                      </Group>
                    </Table.Td>
                  </Table.Tr>
                ))}
              </Table.Tbody>
            </Table>
          ) : (
            <Text size="sm" c="dimmed">
              No browser is registered yet.
            </Text>
          )}
        </section>
      </Stack>
    </>
  );
}
