import { useCallback, useEffect, useEffectEvent, useRef, useState, useSyncExternalStore } from "react";
import { flushSync } from "react-dom";
import { UnauthorizedError } from "../api/readOnlyApi";
import type { BlobApi } from "../api/blobApi";
import { libraryPrefs, recordNotebookAccess } from "../app/libraryPrefs";
import type { FinishedStroke } from "../authoring/capture";
import { DEFAULT_TEXT_SESSION_FONT_SIZE, stepTextFontSize } from "../authoring/textSession";
import { ERASER_RADIUS } from "../model/generated/protocolConstants";
import { displayProjection, legacyOperation } from "../model/nestedFolders";
import { linkJumpLabel, preserveSelection, resolve, resolveLinkTarget, type Selection } from "../model/selection";
import type { SnapshotNotebook, SyncSnapshotV1, SyncStroke, SyncText } from "../model/types";
import { publishTemplateBackground } from "../paper/publishTemplateBackground";
import { publishThenChangePaper, type PaperChangeScope } from "../paper/changePaperPublish";
import type { PageTemplate } from "../paper/paperTemplates";
import type { BlobCache } from "../rendering/background";
import { zoomIn, zoomOut, type ZoomMode } from "../rendering/viewport";
import { VersionedSyncSession, versionedUnauthorized, versionedConflict, versionedTransient, versionedAutoSyncDelay, type VersionedSessionState } from "../replica/coordinator";
import { ReplicaStore } from "../replica/store";
import { setReplicaTeardown, waitReplicaTeardown } from "../replica/teardown";
import { loadBridge, type ProtocolBridge, type VersionedOperation } from "../wasm/bridge";
import igniteLogo from "../assets/ignite.png";
import { AppVersion } from "./AppVersion";
import { NotebookSidebar } from "./NotebookSidebar";
import { PageView, type EraseGesture, type TypeSession } from "./PageView";
import { ThemeToggle } from "./ThemeToggle";

interface Props {
  libraryId: string;
  token: string | null;
  blobs: BlobCache;
  blobApi: BlobApi;
  onUnauthorized: () => void;
  onDisconnect: () => void;
  disconnectLabel: string;
  onChooseLibrary?: () => void;
  onSettings?: () => void;
}

interface ActiveSession {
  session: VersionedSyncSession;
  bridge: ProtocolBridge;
}

interface Shown {
  state: VersionedSessionState;
  snapshot: SyncSnapshotV1;
  selection: Selection | null;
  version: number;
}

const FIT: ZoomMode = { kind: "fit" };

function describe(error: unknown): string {
  return error instanceof Error ? error.message : "Could not synchronize this library.";
}

export function VersionedViewer({ libraryId, token, blobs, blobApi, onUnauthorized, onDisconnect, disconnectLabel, onChooseLibrary, onSettings }: Props) {
  const active = useRef<ActiveSession | null>(null);
  const busyRef = useRef(true);
  const drawing = useRef(false);
  const [busy, setBusy] = useState(true);
  const [fault, setFault] = useState<string | null>(null);
  const [conflict, setConflict] = useState(false);
  const [transient, setTransient] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [notice, setNotice] = useState<string | null>(null);
  const [shown, setShown] = useState<Shown | null>(null);
  const [drawer, setDrawer] = useState(false);
  const [uiMode, setUiMode] = useState<"read" | "ink" | "type">("read");
  const [textFontSize, setTextFontSize] = useState(DEFAULT_TEXT_SESSION_FONT_SIZE);
  const typeSession = useRef<TypeSession | null>(null);
  const [tool, setTool] = useState<"pen" | "eraser">("pen");
  const [zoom, setZoom] = useState<{ pageId: string; mode: ZoomMode } | null>(null);
  const prefs = libraryPrefs();
  const prefsState = useSyncExternalStore(prefs.subscribe, prefs.getState);

  const show = useCallback((state: VersionedSessionState) => {
    if (state.projection.snapshot_version !== 2 || state.head.library_id !== libraryId) throw new Error("Expected an activated V2 library.");
    const snapshot = displayProjection(state.projection);
    if (snapshot.library_id !== libraryId) throw new Error("Projection library mismatch.");
    setShown((prev) => ({
      state, snapshot,
      selection: preserveSelection(prev?.snapshot ?? null, prev?.selection ?? null, snapshot),
      version: (prev?.version ?? 0) + 1,
    }));
  }, [libraryId]);

  const report = useCallback((error: unknown) => {
    if (error instanceof UnauthorizedError || versionedUnauthorized(error)) onUnauthorized();
    else {
      setFault(describe(error));
      setConflict(versionedConflict(error));
      setTransient(versionedTransient(error));
    }
  }, [onUnauthorized]);

  useEffect(() => {
    let live = true;
    let store: ReplicaStore | null = null;
    let session: VersionedSyncSession | null = null;
    const started = waitReplicaTeardown().then(async () => {
      if (!live) return;
      try {
        const bridge = await loadBridge();
        if (!live) return;
        store = await ReplicaStore.openVersioned();
        if (!live) return;
        session = new VersionedSyncSession({
          store, bridge, libraryId, token, requestActivation: false,
          locks: typeof navigator !== "undefined" && navigator.locks ? navigator.locks : null,
        });
        active.current = { session, bridge };
        const result = await session.synchronize();
        if (live) show(result);
      } catch (e) {
        if (live) report(e);
      } finally {
        if (live) {
          busyRef.current = false;
          setBusy(false);
        }
      }
    });
    return () => {
      live = false;
      active.current = null;
      setReplicaTeardown(started.then(async () => {
        await session?.close();
        store?.close();
      }).catch(() => store?.close()));
    };
  }, [libraryId, token, report, show, attempt]);

  const run = async (work: (current: ActiveSession) => Promise<void>, allowDrawing = false, fatal = false): Promise<boolean> => {
    const current = active.current;
    if (!current || busyRef.current || (!allowDrawing && drawing.current)) return false;
    busyRef.current = true;
    setBusy(true);
    setNotice(null);
    try {
      await work(current);
      return true;
    } catch (e) {
      if (active.current === current) {
        if (fatal || e instanceof UnauthorizedError || versionedUnauthorized(e) || versionedConflict(e)) report(e);
        else setNotice(describe(e));
      }
      return false;
    } finally {
      if (active.current === current) {
        busyRef.current = false;
        setBusy(false);
      }
    }
  };

  const finalizeText = async (): Promise<boolean> => {
    if (busyRef.current || drawing.current) return false;
    if (uiMode !== "type") return true;
    const editor = typeSession.current;
    return !editor || (await editor.finalizeActive()) === "success";
  };

  const finalizeTransition = async (): Promise<boolean> => {
    if (!(await finalizeText())) return false;
    if (uiMode === "type") {
      setTextFontSize(DEFAULT_TEXT_SESSION_FONT_SIZE);
      setUiMode("read");
    }
    return true;
  };

  const sync = async (retry = false, automatic = false) => {
    const recoveringEditor = !automatic && fault !== null && uiMode === "type";
    if (recoveringEditor) {
      if (busyRef.current || drawing.current) return;
    } else if (!(await finalizeTransition())) return;
    if (!active.current && !automatic) {
      busyRef.current = true;
      setBusy(true);
      setFault(null);
      setConflict(false);
      setTransient(false);
      setAttempt((n) => n + 1);
      return;
    }
    await run(async ({ session }) => {
      if (retry) await session.retryAfterConflict();
      const state = await session.synchronize(!automatic);
      if (active.current?.session !== session) return;
      show(state);
      setFault(null);
      setConflict(false);
      setTransient(false);
    }, false, true);
  };

  const autoSync = useEffectEvent(() => {
    if (uiMode === "read" && !busyRef.current && !drawing.current && navigator.onLine !== false) {
      void sync(false, true);
    }
  });
  const autoDelay = versionedAutoSyncDelay({
    mode: uiMode, busy, fault: fault !== null, transient,
    pending: shown?.state.pending ?? 0, accepted: shown?.state.accepted ?? 0,
    gate: shown?.state.head.accept_nested_folders ?? false,
  });
  const projectionVersion = shown?.version ?? 0;
  useEffect(() => {
    if (autoDelay === null) return;
    let timer: ReturnType<typeof setTimeout>;
    const tick = () => {
      autoSync();
      timer = setTimeout(tick, autoDelay);
    };
    timer = setTimeout(tick, autoDelay);
    const online = () => autoSync();
    window.addEventListener("online", online);
    return () => {
      clearTimeout(timer);
      window.removeEventListener("online", online);
    };
  }, [autoDelay, projectionVersion]);

  const commitOne = async (current: ActiveSession, operation: VersionedOperation, operationId?: string) => {
    const row = await current.session.commit({ operation_id: operationId ?? current.bridge.mintId("operation"), operation });
    if (active.current !== current) return row;
    try {
      const state = await current.session.currentView();
      if (active.current === current) show(state);
    } catch (e) {
      if (active.current === current) {
        report(e);
        setNotice("The operation was saved locally. Refresh before editing further.");
      }
    }
    return row;
  };

  const commit = (operation: VersionedOperation, operationId?: string, allowDrawing = false): Promise<boolean> =>
    run(async (current) => { await commitOne(current, operation, operationId); }, allowDrawing);

  const commitTransition = async (operation: VersionedOperation): Promise<boolean> => {
    if (!(await finalizeTransition())) return false;
    return commit(operation);
  };

  const select = async (selection: Selection) => {
    if (!(await finalizeTransition())) return;
    setShown((prev) => prev ? { ...prev, selection } : null);
    setDrawer(false);
    recordNotebookAccess(selection.notebookId);
  };

  const leave = async (action: () => void) => {
    if (!(await finalizeTransition())) return;
    if ((shown?.state.pending ?? 0) > 0 && !window.confirm("Unsynced operations are saved on this browser. Leave this library?")) return;
    action();
  };

  const current = shown ? resolve(shown.snapshot, shown.selection) : null;
  const notebook = current?.notebook;
  const page = current?.page;
  const writable = Boolean(shown?.state.head.accept_nested_folders && !fault);
  const reason = fault ?? (shown?.state.head.accept_nested_folders ? null : "Server has paused nested-folder editing.");
  const selection = shown?.selection;
  const mode = zoom && zoom.pageId === page?.page_id ? zoom.mode : FIT;

  const createNotebook = async (title: string, folderId: string | null, template: PageTemplate) => {
    if (!(await finalizeTransition())) return false;
    return run(async (session) => {
      const { background } = await publishTemplateBackground(template, blobApi);
      if (active.current !== session) return;
      const id = session.bridge.mintId("notebook");
      const pageId = session.bridge.mintId("page");
      const after = shown?.snapshot.notebooks.at(-1)?.notebook_id;
      await commitOne(session, legacyOperation({
        type: "create_notebook", notebook_id: id, title,
        ...(after ? { after_notebook_id: after } : {}),
        first_page: { page_id: pageId, background, render: session.bridge.createNotebookRender() },
      }));
      if (folderId) {
        try {
          await commitOne(session, legacyOperation({ type: "set_notebook_folder", notebook_id: id, folder_id: folderId }));
        } catch (e) {
          if (active.current === session) setNotice("Notebook created in Home, but filing failed: " + describe(e));
        }
      }
      if (active.current !== session) return;
      setShown((prev) => prev ? { ...prev, selection: { notebookId: id, pageId } } : null);
    });
  };

  const onTextCommit = (intent:
    | { kind: "add" | "update"; text: SyncText; notebook_id: string; page_id: string }
    | { kind: "delete"; text_id: string; notebook_id: string; page_id: string }
  ): Promise<boolean> => {
    if (!writable) return Promise.resolve(false);
    const { notebook_id, page_id } = intent;
    return commit(legacyOperation(intent.kind === "delete"
      ? { type: "delete_text", notebook_id, page_id, text_id: intent.text_id }
      : { type: intent.kind === "add" ? "add_text" : "update_text", notebook_id, page_id, text: intent.text }));
  };

  const switchMode = async (next: "read" | "ink" | "type") => {
    if (!(await finalizeText())) return;
    if (uiMode === "type" && next !== "type") setTextFontSize(DEFAULT_TEXT_SESSION_FONT_SIZE);
    setUiMode(next);
  };

  const changePaper = async (args: {
    notebook: SnapshotNotebook;
    template: PageTemplate;
    scope: PaperChangeScope;
    onProgress?: (done: number, total: number) => void;
    isCancelled?: () => boolean;
  }): Promise<boolean> => {
    if (!writable || !(await finalizeTransition())) return false;
    let ok = false;
    const completed = await run(async (session) => {
      const result = await publishThenChangePaper({
        ...args,
        currentPageId: notebook?.notebook_id === args.notebook.notebook_id ? page?.page_id ?? null : args.notebook.pages[0]?.page_id ?? null,
        blobApi,
        stillValid: () => active.current === session,
        setPageBackgroundAccepted: async () => {
          try {
            const state = await session.session.synchronize(false);
            if (active.current !== session) return false;
            show(state);
            return state.head.accept_nested_folders && state.head.accept_set_page_background === true;
          } catch (e) {
            if (active.current === session) report(e);
            return false;
          }
        },
        commit: async (intent) => {
          if (active.current !== session) return false;
          try {
            await commitOne(session, legacyOperation(intent));
            return true;
          } catch (e) {
            if (active.current === session) report(e);
            return false;
          }
        },
      });
      ok = result.ok;
      if (active.current === session) setNotice(result.notice);
    });
    return completed && ok;
  };

  const stroke = async (s: FinishedStroke): Promise<string | null> => {
    if (!writable || !notebook || !page) return null;
    let id: string | null = null;
    const ok = await run(async (session) => {
      id = session.bridge.mintId("stroke");
      await commitOne(session, legacyOperation({
        type: "add_stroke", notebook_id: notebook.notebook_id, page_id: page.page_id,
        stroke: { stroke_id: id, root_id: id, style: s.style, points: s.points },
      }));
    }, true);
    return ok ? id : null;
  };

  const erase = (g: EraseGesture) => notebook && page && writable ? commit(legacyOperation({
    type: "erase_region", notebook_id: notebook.notebook_id, page_id: page.page_id,
    observed_roots: g.observed_roots, path: g.path, radius: ERASER_RADIUS,
  }), g.operation_id, true) : Promise.resolve(false);

  const previewErase = (base: readonly SyncStroke[], g: EraseGesture) => {
    try {
      const result = active.current?.bridge.projectPage(base, [{ op: "erase", ...g }]);
      return result ? { strokes: result.strokes, changed: result.changed[0] === true } : null;
    } catch {
      return null;
    }
  };

  const undo = () => {
    const root = page?.strokes.at(-1)?.root_id;
    if (writable && notebook && page && root) void commitTransition(legacyOperation({
      type: "delete_stroke_lineage", notebook_id: notebook.notebook_id, page_id: page.page_id, root_id: root,
    }));
  };

  const insert = async () => {
    if (!notebook || !page || !writable || !(await finalizeTransition())) return;
    void run(async (session) => {
      const id = session.bridge.mintId("page");
      await commitOne(session, legacyOperation({
        type: "create_page", notebook_id: notebook.notebook_id, after_page_id: page.page_id,
        page: { page_id: id, background: page.background, render: page.render },
      }));
      if (active.current === session) setShown((prev) => prev ? { ...prev, selection: { notebookId: notebook.notebook_id, pageId: id } } : null);
    });
  };

  const go = (delta: number) => {
    if (!current || !notebook) return;
    const target = notebook.pages[current.pageIndex + delta];
    if (target) void select({ notebookId: notebook.notebook_id, pageId: target.page_id });
  };

  const selectNotebook = (n: SnapshotNotebook) => {
    if (n.pages[0]) void select({ notebookId: n.notebook_id, pageId: n.pages[0].page_id });
  };

  return (
    <div className="viewer">
      <header className="topbar">
        <button className="btn icon drawer-toggle" aria-label="Notebooks" aria-expanded={drawer} onClick={() => setDrawer((v) => !v)}>☰</button>
        <span className="brand"><img className="brand-logo" src={igniteLogo} alt="Ignite" /></span>
        <span className="spacer" />
        {onChooseLibrary && <button className="btn subtle" disabled={busy} onClick={() => leave(onChooseLibrary)}>Libraries</button>}
        <button className="btn" data-testid="nested-sync" disabled={busy} onClick={() => void sync()}>{busy ? "Working…" : "Sync"}</button>
        <span role="status" className="sync-status">{shown ? `${shown.state.pending} pending` : "V2 library"}</span>
        {onSettings && <button className="btn subtle" disabled={busy} onClick={() => leave(onSettings)}>Settings</button>}
        <ThemeToggle />
        <button className="btn subtle" disabled={busy} onClick={() => leave(onDisconnect)}>{disconnectLabel}</button>
      </header>
      {fault && <div className="banner conflict" role="alert"><span>{fault}</span><button className="btn subtle" disabled={busy} onClick={() => void sync(conflict)}>Retry</button></div>}
      {notice && <div className="banner warn" role="status">{notice}<button className="btn subtle" onClick={() => setNotice(null)} aria-label="Dismiss">×</button></div>}
      <div className="main">
        {shown && <nav className={`sidebar ${drawer ? "open" : ""}`} aria-label="Notebooks" data-testid="notebooks">
          <NotebookSidebar
            notebooks={shown.snapshot.notebooks}
            folders={shown.snapshot.folders}
            membership={new Map(shown.snapshot.notebooks.flatMap((n) => n.folder_id ? [[n.notebook_id, n.folder_id] as const] : []))}
            selectedId={notebook?.notebook_id ?? ""}
            currentPageId={page?.page_id ?? ""}
            onSelect={selectNotebook}
            readOnlyReason={busy ? "Working…" : reason}
            mintFolderId={() => active.current!.bridge.mintId("folder")}
            commit={(intent) => commitTransition(legacyOperation(intent))}
            commitNested={commitTransition}
            createNotebook={createNotebook}
            renameNotebook={(id, title) => commitTransition(legacyOperation({ type: "rename_notebook", notebook_id: id, title }))}
            deleteNotebook={(id) => commitTransition(legacyOperation({ type: "delete_notebook", notebook_id: id }))}
            canDeleteNotebook={shown.snapshot.notebooks.length > 1}
            canChangePaper={shown.state.head.accept_set_page_background === true}
            changePaper={changePaper}
            sortMode={prefsState.sortMode}
            access={prefsState.access}
            onCycleSort={() => { prefs.cycleSortMode(); }}
          />
        </nav>}
        {drawer && <div className="scrim" onClick={() => setDrawer(false)} />}
        <main className="page-pane">
          {shown && notebook && page ? <PageView
            page={page} notebookId={notebook.notebook_id} pageSize={shown.snapshot.page_space}
            blobs={blobs} mode={mode} version={shown.version}
            pendingCount={shown.state.pending} pendingOpIds={new Set(shown.state.pendingOperationIds)}
            onZoom={(m) => setZoom({ pageId: page.page_id, mode: m })}
            writing={uiMode === "ink" && writable && !busy} drawWithTouch tool={tool}
            typing={uiMode === "type"}
            textFontSize={textFontSize}
            onTextFontSizeChange={setTextFontSize}
            mintTextId={() => active.current!.bridge.mintId("text")}
            onTextCommit={onTextCommit}
            onTypeSession={(session) => { typeSession.current = session; }}
            onActivateText={(text) => {
              if (!writable || busyRef.current || drawing.current) return;
              void (async () => {
                flushSync(() => setUiMode("type"));
                const opened = await typeSession.current?.edit(text);
                if (opened === false) setUiMode("read");
              })();
            }}
            mintOperationId={() => active.current!.bridge.mintId("operation")}
            onStroke={stroke} onErase={erase} previewErase={previewErase}
            onDrawingChange={(v) => { drawing.current = v; }} onRefused={setNotice}
            onLinkClick={(link) => { const target = resolveLinkTarget(shown.snapshot, link); if (target) void select(target); }}
            linkLabel={(link) => linkJumpLabel(shown.snapshot, link)}
          /> : <div className="center-screen">{busy ? "Verifying library…" : "No verified page available."}</div>}
        </main>
      </div>
      <footer className="bottombar">
        <div className="nav-group">
          <button className="btn" disabled={busy || !current || current.pageIndex === 0} onClick={() => go(-1)} aria-label="Previous page">‹</button>
          <span className="page-label">{current ? `${current.pageIndex + 1} of ${current.notebook.pages.length}` : "—"}</span>
          <button className="btn" disabled={busy || !current || current.pageIndex + 1 >= current.notebook.pages.length} onClick={() => go(1)} aria-label="Next page">›</button>
          <button className="btn" disabled={busy || (!writable && uiMode !== "ink")} aria-pressed={uiMode === "ink"} onClick={() => void switchMode(uiMode === "ink" ? "read" : "ink")}>Write</button>
          <button className="btn" disabled={busy || (!writable && uiMode !== "type")} aria-pressed={uiMode === "type"} onClick={() => void switchMode(uiMode === "type" ? "read" : "type")}>Type</button>
          {uiMode === "ink" && <button className="btn" disabled={busy} onClick={() => { if (!drawing.current) setTool((t) => t === "pen" ? "eraser" : "pen"); }}>{tool === "pen" ? "Pen" : "Eraser"}</button>}
          {uiMode === "type" && <><button className="btn" disabled={busy} aria-label="Smaller text" onClick={() => {
            const next = stepTextFontSize(textFontSize, -1);
            setTextFontSize(next);
            typeSession.current?.setFontSize(next);
          }}>A−</button><button className="btn" disabled={busy} aria-label="Larger text" onClick={() => {
            const next = stepTextFontSize(textFontSize, 1);
            setTextFontSize(next);
            typeSession.current?.setFontSize(next);
          }}>A+</button></>}
          <button className="btn" disabled={busy || !writable || !page?.strokes.length} onClick={undo}>Undo</button>
          <button className="btn" disabled={busy || !writable || !page} onClick={insert}>Insert page</button>
          <button className="btn" disabled={busy || !writable || !notebook || notebook.pages.length < 2} onClick={() => {
            if (!drawing.current && notebook && page && window.confirm("Delete this page?")) void commitTransition(legacyOperation({ type: "delete_page", notebook_id: notebook.notebook_id, page_id: page.page_id }));
          }}>Delete page</button>
        </div>
        <div className="zoom-group">
          <button className="btn" disabled={!selection} onClick={() => page && setZoom({ pageId: page.page_id, mode: FIT })}>Fit</button>
          <button className="btn" disabled={!selection} onClick={() => page && setZoom({ pageId: page.page_id, mode: zoomOut(mode) })}>−</button>
          <button className="btn" disabled={!selection} onClick={() => page && setZoom({ pageId: page.page_id, mode: zoomIn(mode) })}>+</button>
        </div>
        <AppVersion />
      </footer>
    </div>
  );
}
