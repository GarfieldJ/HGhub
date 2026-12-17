// Browser/Server Web bridge: activates ONLY when running outside Tauri desktop/mobile WebView.
// Routes all Tauri IPC commands (`hpp_manage`, `app_boot`, `security_set`, etc.) to the
// same-origin Rust HTTP backend (`/api/*`), leaving native Tauri builds 100% untouched.

function pickPluginFilesInBrowser(): Promise<string[]> {
  return new Promise((resolve, reject) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".js,.json";
    input.multiple = true;
    input.onchange = async () => {
      try {
        const selected = Array.from(input.files || []);
        if (!selected.length) return resolve([]);
        const files = await Promise.all(
          selected.map(async (file) => ({ name: file.name, content: await file.text() })),
        );
        const res = await fetch("/api/upload-plugin", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ files }),
        });
        const data = await res.json();
        if (!res.ok || !data.ok) throw new Error(data.error || "插件上传失败");
        resolve(data.paths || []);
      } catch (err) {
        reject(err);
      }
    };
    input.oncancel = () => resolve([]);
    input.click();
  });
}

if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
  document.documentElement.classList.add("hghub-web-mode");

  Object.assign(window, {
    __TAURI_EVENT_PLUGIN_INTERNALS__: {
      unregisterListener() {},
    },
    __TAURI_INTERNALS__: {
      async invoke(cmd: string, args: Record<string, unknown> = {}) {
        if (cmd === "hpp_manage") {
          const res = await fetch("/api/hpp", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(args),
          });
          const data = await res.json();
          if (!data.ok) throw data.error;
          return data.value;
        }
        if (cmd === "app_boot") {
          const res = await fetch("/api/boot");
          return await res.json();
        }
        if (cmd === "security_set") {
          const res = await fetch("/api/security", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ strict: Boolean(args.strict) }),
          });
          const data = await res.json();
          if (!res.ok || !data.ok) throw new Error(data.error || "切换安全模式失败");
          return Boolean(data.strict_security);
        }
        if (cmd === "pick_plugin_files") {
          return await pickPluginFilesInBrowser();
        }
        if (cmd === "pick_plugin_directory") {
          return [];
        }
        if (cmd === "open_url" || cmd === "open_external_media") {
          const url = typeof args.url === "string" ? args.url : "";
          if (url) window.open(url, "_blank", "noopener,noreferrer");
          return;
        }
        if (
          cmd === "debug_log" ||
          cmd === "set_orientation" ||
          cmd === "set_immersive" ||
          cmd === "set_system_bar_color"
        ) {
          return;
        }
        if (cmd.startsWith("plugin:window|")) {
          if (cmd.endsWith("is_maximized") || cmd.endsWith("is_always_on_top")) return false;
          if (cmd.endsWith("is_fullscreen")) return Boolean(document.fullscreenElement);
          if (cmd.endsWith("set_fullscreen")) {
            if (args.value && !document.fullscreenElement) {
              await document.documentElement.requestFullscreen?.().catch(() => {});
            } else if (!args.value && document.fullscreenElement) {
              await document.exitFullscreen?.().catch(() => {});
            }
          }
          return;
        }
        if (
          cmd === "plugin:app|exit" ||
          cmd === "plugin:app|registerListener" ||
          cmd === "plugin:app|remove_listener" ||
          cmd === "plugin:event|unlisten"
        ) {
          return;
        }
        if (cmd === "plugin:event|listen") return 1;
        return null;
      },
      transformCallback() {
        return 1;
      },
      unregisterCallback() {},
      metadata: {
        currentWindow: { label: "main" },
        currentWebview: { label: "main" },
      },
    },
  });
}
