# LettuceAI UI

React 19 frontend loaded by `apps/tauri`. Built with Vite, strict TypeScript, Tailwind CSS v4, `@lettuceai/crisp`, TanStack Router, and TanStack Query, managed with Bun (>= 1.4.3).

## Running

```bash
bun install
bun run dev          # browser dev mode with mock transport on http://localhost:1420
bun run check        # typecheck (bun --check) + oxlint + tests
bun run build        # typecheck + production bundle to dist/
bun run bindings:generate  # regenerate src/api/generated/bindings.ts from Rust
```

Run `cargo tauri dev` in `apps/tauri` to start the Vite dev server inside the desktop shell. On mobile dev builds, Tauri sets `TAURI_DEV_HOST` and HMR runs on port 1421.

Do not put inline `<style>` or `<script>` tags in `index.html`: Tauri's CSP would drop `'unsafe-inline'` and break React `style` attributes.

## Layout and boundaries

- `src/app/`: bootstrap, providers (`AppEventBridge`, theme, motion, i18n), code-based TanStack Router tree, root shell, and error boundaries.
- `src/api/`: the only layer allowed to import `@tauri-apps/*` or read `__TAURI_INTERNALS__`. Wraps `generated/bindings.ts` behind `Transport` (`tauri-transport.ts` in the shell, `mock-transport.ts` in browser dev/tests), `ApiClient` (`client.ts`), and `query-keys.ts`.
- `src/features/`: one folder per product feature, imported only through `@/features/<name>` (`index.ts`).
- `src/entities/`: shared domain UI blocks (`model`, `provider`, etc.); may import `shared/` and generated types, never a feature.
- `src/shared/`: feature-agnostic UI components, i18n (`src/shared/i18n/locales/`), hooks, formatting, and test helpers.

These import boundaries are enforced by `oxlint` and verified by `test/lint-boundaries.test.ts` and `test/architecture.test.ts`.

## Data flow and localization

Server state lives in TanStack Query with `staleTime: Infinity` and no automatic retries or focus refetches. `AppEventBridge` subscribes once to the backend `AppEvent` stream and invalidates the matching query key prefixes from `appEventInvalidations`. Streaming calls (`conversation_send`, `job_watch`) deliver events through an `AbortSignal`-scoped callback rather than the query cache.

All user-facing text goes through `i18next` (`react-i18next`) with typed keys (`i18next.d.ts`). `react/jsx-no-literals` and `cimode` tests catch hardcoded strings. Backend errors surface as `ApiFailure` and map to localized copy by error code rather than showing the raw English log message.

Media is never passed as bytes or base64: images use the backend-provided `AssetRef.url` (or `preview_url` in grids), and uploads pass picked file paths or Android `content://` URIs.
