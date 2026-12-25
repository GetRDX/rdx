// Dedicated module worker for running Web Connect's 64 MiB Argon2id OPAQUE KDF off the UI thread.
// Falls back cleanly to main-thread execution in guest.js when Web Workers are unavailable.
import init, { WebPassword } from "./pkg/rdx_guest_page.js";

export function createPasswordWorkerHandler({ initWasm = init, Password = WebPassword, post } = {}) {
  let wasmReady = null;
  let generation = 0;
  const active = new Map();
  const inFlight = new Set();
  const cancelled = new Set();

  async function ensureWasm(wasmUrl) {
    if (!wasmReady) {
      wasmReady = Promise.resolve(wasmUrl ? initWasm(wasmUrl) : initWasm()).catch((error) => {
        wasmReady = null;
        throw error;
      });
    }
    return wasmReady;
  }

  function dropEntry(id) {
    const entry = active.get(id);
    if (entry) {
      active.delete(id);
      try {
        entry.free?.();
      } catch (_error) {
        // Already freed.
      }
    }
  }

  return async function handleMessage(data) {
    if (!data || typeof data.type !== "string") return;
    const { id } = data;
    switch (data.type) {
      case "start": {
        const startGen = generation;
        cancelled.delete(id);
        dropEntry(id);
        inFlight.add(id);
        try {
          await ensureWasm(data.wasmUrl);
        } catch (error) {
          inFlight.delete(id);
          if (!cancelled.delete(id) && generation === startGen) {
            post({ type: "error", id, code: typeof error === "string" ? error : "refused" });
          }
          return;
        }
        inFlight.delete(id);
        // Never materialize or retain plaintext WebPassword state if cancelled during WASM init.
        if (cancelled.delete(id) || generation !== startGen) {
          return;
        }
        try {
          const password = Password.start(data.password ?? "");
          if (typeof password.request !== "function" || typeof password.finish !== "function") {
            password.free?.();
            post({ type: "error", id, code: "unsupported" });
            return;
          }
          const request = new Uint8Array(password.request());
          active.set(id, password);
          post({ type: "started", id, request }, [request.buffer]);
        } catch (error) {
          post({ type: "error", id, code: typeof error === "string" ? error : "refused" });
        }
        return;
      }
      case "finish": {
        cancelled.delete(id);
        const password = active.get(id);
        active.delete(id);
        if (!password) {
          post({ type: "error", id, code: "refused" });
          return;
        }
        let finished = null;
        try {
          const answer = data.answer instanceof Uint8Array ? data.answer : new Uint8Array(data.answer);
          const grant = data.grant instanceof Uint8Array ? data.grant : new Uint8Array(data.grant);
          finished = password.finish(answer, grant);
          const last = new Uint8Array(finished.last);
          const psk = new Uint8Array(finished.psk);
          post({ type: "finished", id, last, psk }, [last.buffer, psk.buffer]);
        } catch (error) {
          post({ type: "error", id, code: typeof error === "string" ? error : "refused" });
        } finally {
          try {
            finished?.free?.();
          } catch (_error) {
            // Already freed.
          }
          try {
            password.free?.();
          } catch (_error) {
            // Already freed.
          }
        }
        return;
      }
      case "cancel":
        if (inFlight.has(id)) cancelled.add(id);
        dropEntry(id);
        return;
      case "close":
        generation += 1;
        cancelled.clear();
        for (const key of Array.from(active.keys())) dropEntry(key);
        return;
      default:
        return;
    }
  };
}

if (typeof self !== "undefined" && typeof self.postMessage === "function") {
  const handle = createPasswordWorkerHandler({
    post: (message, transfer = []) => self.postMessage(message, transfer),
  });
  self.onmessage = ({ data }) => {
    void handle(data);
    if (data?.type === "close") self.close();
  };
}
