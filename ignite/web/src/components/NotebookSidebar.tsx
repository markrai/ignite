// Library sidebar: folders first (each expands to its notebooks), then the notebooks in no
// folder — the Kindle Home order. Folder edits (new, rename, delete, add/change/remove a
// notebook's folder) are durable replica operations: `commit` queues exactly one folder
// operation through the sync coordinator. What is shown is the reducer's projection of the
// snapshot plus pending folder operations, computed by the caller. The sort button only
// changes presentation (see model/librarySort.ts): folder membership and the canonical arrays
// are never touched, and nothing is committed.

import { useEffect, useMemo, useRef, useState } from "react";
import { orderLibrary, SORT_LABELS, type SortMode } from "../model/librarySort";
import type { SnapshotFolder, SnapshotNotebook } from "../model/types";
import { ProtocolViolation, validateTitle } from "../model/validate";
import { changePaperTargets, PaperChangeRun, targetsIncludeCustomPaper, type PaperChangeScope } from "../paper/changePaperPublish";
import { PAGE_TEMPLATE_CHOICES, pageTemplateLabel, type PageTemplate } from "../paper/paperTemplates";
import type { FolderIntent } from "../replica/store";
import { folderLabel, folderPath, moveTargets, MAX_FOLDER_DEPTH, type NestedFolderIntent } from "../model/nestedFolders";
import { FolderIcon, ListSortDescendingIcon, NotebookIcon } from "./Icons";

interface Props {
  notebooks: readonly SnapshotNotebook[];
  folders: readonly SnapshotFolder[];
  /** notebook_id → folder_id (projected). */
  membership: ReadonlyMap<string, string>;
  selectedId: string;
  currentPageId: string;
  onSelect: (n: SnapshotNotebook) => void;
  /** Null when folders can be edited; otherwise why not (shown as a tooltip). */
  readOnlyReason: string | null;
  mintFolderId: () => string;
  /** Queue one folder operation; resolves false when nothing was queued. */
  commit: (intent: FolderIntent) => Promise<boolean>;
  commitNested?: (intent: NestedFolderIntent) => Promise<boolean>;
  canChangePaper?: boolean;
  createNotebook: (title: string, folderId: string | null, template: PageTemplate) => Promise<boolean>;
  changePaper: (args: {
    notebook: SnapshotNotebook;
    template: PageTemplate;
    scope: PaperChangeScope;
    onProgress?: (done: number, total: number) => void;
    isCancelled?: () => boolean;
  }) => Promise<boolean>;
  renameNotebook: (notebookId: string, title: string) => Promise<boolean>;
  deleteNotebook: (notebookId: string) => Promise<boolean>;
  canDeleteNotebook: boolean;
  /** Replica-local display order and this browser's open history (never synced). */
  sortMode: SortMode;
  access: ReadonlyMap<string, number>;
  onCycleSort: () => void;
}

type Dialog =
  | { kind: "name"; heading: string; submit: string; initial: string; folderId: string | null; parentId?: string }
  | { kind: "move-folder"; folder: SnapshotFolder }
  | { kind: "folder-menu"; folder: SnapshotFolder }
  | { kind: "notebook-menu"; notebook: SnapshotNotebook; folderId: string | null }
  | { kind: "pick"; notebook: SnapshotNotebook; exclude: string | null }
  | { kind: "select-paper"; folderId: string | null; titleDefault: string }
  | { kind: "notebook-name"; heading: string; submit: string; initial: string; notebookId: string | null; folderId: string | null; template?: PageTemplate }
  | { kind: "confirm-delete"; folder: SnapshotFolder }
  | { kind: "confirm-delete-notebook"; notebook: SnapshotNotebook }
  | { kind: "change-paper-select"; notebook: SnapshotNotebook }
  | { kind: "change-paper-scope"; notebook: SnapshotNotebook; template: PageTemplate }
  | { kind: "change-paper-confirm"; notebook: SnapshotNotebook; template: PageTemplate; scope: PaperChangeScope; customPages: boolean }
  | { kind: "change-paper-progress"; done: number; total: number };

function pages(n: SnapshotNotebook): string {
  return `${n.pages.length} ${n.pages.length === 1 ? "page" : "pages"}`;
}

export function NotebookSidebar({
  notebooks,
  folders,
  membership,
  selectedId,
  currentPageId,
  onSelect,
  readOnlyReason,
  mintFolderId,
  commit,
  commitNested,
  canChangePaper = true,
  createNotebook,
  changePaper,
  renameNotebook,
  deleteNotebook,
  canDeleteNotebook,
  sortMode,
  access,
  onCycleSort,
}: Props) {
  const [dialog, setDialog] = useState<Dialog | null>(null);
  // Per-folder expand/collapse chosen by the user; otherwise a folder is expanded only while it
  // holds the selected notebook (so the selection is visible).
  const [expandedBy, setExpandedBy] = useState<ReadonlyMap<string, boolean>>(new Map());
  const paperRun = useRef(new PaperChangeRun());
  const editable = readOnlyReason === null;

  const pageForNotebook = (notebook: SnapshotNotebook) =>
    notebook.notebook_id === selectedId ? currentPageId : (notebook.pages[0]?.page_id ?? null);

  const applyChangePaper = async (notebook: SnapshotNotebook, template: PageTemplate, scope: PaperChangeScope) => {
    if (!paperRun.current.tryBegin()) return;
    const total = changePaperTargets(notebook, scope, pageForNotebook(notebook)).length;
    if (scope === "all" && total > 1) {
      setDialog({ kind: "change-paper-progress", done: 0, total });
    } else {
      setDialog(null);
    }
    try {
      await changePaper({
        notebook,
        template,
        scope,
        onProgress: (done, progressTotal) => setDialog({ kind: "change-paper-progress", done, total: progressTotal }),
        isCancelled: () => paperRun.current.isCancelled(),
      });
    } finally {
      paperRun.current.finish();
      setDialog(null);
    }
  };

  const openChangePaperConfirm = async (notebook: SnapshotNotebook, template: PageTemplate, scope: PaperChangeScope) => {
    if (paperRun.current.busy) return;
    const targets = changePaperTargets(notebook, scope, pageForNotebook(notebook));
    const customPages = await targetsIncludeCustomPaper(targets);
    setDialog({ kind: "change-paper-confirm", notebook, template, scope, customPages });
  };

  const members = useMemo(
    () => orderLibrary(notebooks, folders, membership, sortMode, access),
    [notebooks, folders, membership, sortMode, access],
  );

  const selectedFolder = membership.get(selectedId);
  const selectedPath = selectedFolder ? folderPath(folders, selectedFolder).map((f) => f.folder_id) : [];
  const isOpen = (id: string) => expandedBy.get(id) ?? selectedPath.includes(id);
  const toggle = (id: string) => setExpandedBy((m) => new Map(m).set(id, !isOpen(id)));

  const run = async (intent: FolderIntent) => {
    setDialog(null);
    await commit(intent);
  };

  const notebookRow = (n: SnapshotNotebook, folderId: string | null) => {
    const selected = n.notebook_id === selectedId;
    return (
      <li key={n.notebook_id} className="notebook-row">
        <button
          className={`notebook ${selected ? "selected" : ""}`}
          aria-current={selected ? "true" : undefined}
          data-testid="notebook-item"
          data-notebook-id={n.notebook_id}
          data-folder-id={folderId ?? undefined}
          onClick={() => onSelect(n)}
        >
          <span className="notebook-title">
            <span className="row-icon" aria-hidden>
              <NotebookIcon />
            </span>{" "}
            {n.title}
          </span>
          <span className="notebook-pages">{pages(n)}</span>
        </button>
        <button
          className="btn subtle row-menu"
          aria-label={`${n.title} options`}
          data-testid="notebook-menu"
          disabled={!editable}
          title={readOnlyReason ?? undefined}
          onClick={() => setDialog({ kind: "notebook-menu", notebook: n, folderId })}
        >
          ⋯
        </button>
      </li>
    );
  };

  const childrenOf = (parent?: string) => members.folders.filter((f) => f.parent_folder_id === parent);
  const runNested = async (intent: NestedFolderIntent) => {
    setDialog(null);
    await commitNested?.(intent);
  };

  const folderRow = (f: SnapshotFolder): React.ReactNode => {
          const list = members.byFolder.get(f.folder_id) ?? [];
          const children = childrenOf(f.folder_id);
          const expanded = isOpen(f.folder_id);
          return (
            <li key={f.folder_id} className="folder" data-testid="folder-item" data-folder-id={f.folder_id}>
              <div className="folder-row">
                <button className="folder-toggle" aria-expanded={expanded} data-testid="folder-toggle" onClick={() => toggle(f.folder_id)}>
                  <span className="folder-title"><span className="row-icon" aria-hidden><FolderIcon /></span> {f.title}</span>
                  <span className="notebook-pages">{children.length ? `${children.length} F / ${list.length} N` : list.length}</span>
                </button>
                <button className="btn subtle row-menu" aria-label={`${f.title} folder options`} data-testid="folder-menu" disabled={!editable} title={readOnlyReason ?? undefined} onClick={() => setDialog({ kind: "folder-menu", folder: f })}>⋯</button>
              </div>
              {expanded && (
                <ul className="folder-notebooks">
                  {children.map(folderRow)}
                  {list.length === 0 && children.length === 0 ? (
                    <li className="folder-empty">
                      {editable ? <button className="btn subtle" data-testid="folder-new-notebook" onClick={() => setDialog({ kind: "select-paper", folderId: f.folder_id, titleDefault: `Notebook ${notebooks.length + 1}` })}>+ Notebook</button> : "Empty"}
                    </li>
                  ) : list.map((n) => notebookRow(n, f.folder_id))}
                </ul>
              )}
            </li>
          );
  };

  return (
    <>
      <div className="sidebar-head">
        <div className="sidebar-actions">
          <button
            className="btn icon subtle new-notebook"
            data-testid="new-notebook"
            disabled={!editable}
            aria-label="New notebook"
            title={readOnlyReason ?? "New notebook"}
            onClick={() =>
              setDialog({ kind: "select-paper", folderId: null, titleDefault: `Notebook ${notebooks.length + 1}` })
            }
          >
            <NotebookIcon />
          </button>
          <button
            className="btn icon subtle new-folder"
            data-testid="new-folder"
            disabled={!editable}
            aria-label="New folder"
            title={readOnlyReason ?? "New folder"}
            onClick={() => setDialog({ kind: "name", heading: "New folder", submit: "Create", initial: `Folder ${folders.length + 1}`, folderId: null })}
          >
            <FolderIcon />
          </button>
          <button
            className="btn icon subtle sort-order"
            data-testid="sort-order"
            data-sort-mode={sortMode}
            aria-label={`Change sort order — ${SORT_LABELS[sortMode]}`}
            title={`Change sort order — ${SORT_LABELS[sortMode]}`}
            onClick={onCycleSort}
          >
            <ListSortDescendingIcon />
          </button>
        </div>
        {readOnlyReason && (
          <p className="sidebar-readonly" data-testid="library-readonly" role="status">
            {readOnlyReason}
          </p>
        )}
      </div>
      <ul>
        {childrenOf().map(folderRow)}
        {members.top.map((n) => notebookRow(n, null))}
      </ul>
      {dialog && (
        <SidebarDialog
          dialog={dialog}
          folders={folders}
          nested={commitNested !== undefined}
          canChangePaper={canChangePaper}
          runNested={runNested}
          onClose={() => {
            if (dialog.kind === "change-paper-progress") {
              paperRun.current.cancel();
              return;
            }
            setDialog(null);
          }}
          onOpen={setDialog}
          onChangePaperConfirm={(notebook, template, scope) => void openChangePaperConfirm(notebook, template, scope)}
          onChangePaperApply={(notebook, template, scope) => void applyChangePaper(notebook, template, scope)}
          onCancelPaperChange={() => {
            paperRun.current.cancel();
          }}
          onSubmitName={async (title, folderId, parentId) => {
            if (folderId !== null) return run({ type: "rename_folder", folder_id: folderId, title });
            let id: string;
            try {
              id = mintFolderId();
            } catch {
              setDialog(null);
              return;
            }
            if (commitNested) {
              return runNested({ type: "create_nested_folder", folder_id: id, title, ...(parentId ? { parent_folder_id: parentId } : {}) });
            }
            return run({ type: "create_folder", folder_id: id, title });
          }}
          onSubmitNotebook={async (title, notebookId, folderId, template) => {
            setDialog(null);
            if (notebookId) {
              await renameNotebook(notebookId, title);
              return;
            }
            await createNotebook(title, folderId, template ?? "blank");
          }}
          onDeleteNotebook={async (id) => {
            setDialog(null);
            await deleteNotebook(id);
          }}
          canDeleteNotebook={canDeleteNotebook}
          run={run}
        />
      )}
    </>
  );
}

function SidebarDialog({
  dialog,
  folders,
  nested,
  canChangePaper,
  runNested,
  onClose,
  onOpen,
  onSubmitName,
  onSubmitNotebook,
  onDeleteNotebook,
  canDeleteNotebook,
  run,
  onChangePaperConfirm,
  onChangePaperApply,
  onCancelPaperChange,
}: {
  dialog: Dialog;
  folders: readonly SnapshotFolder[];
  nested: boolean;
  canChangePaper: boolean;
  runNested: (intent: NestedFolderIntent) => Promise<void>;
  onClose: () => void;
  onOpen: (d: Dialog) => void;
  onSubmitName: (title: string, folderId: string | null, parentId?: string) => Promise<void>;
  onSubmitNotebook: (title: string, notebookId: string | null, folderId: string | null, template?: PageTemplate) => Promise<void>;
  onDeleteNotebook: (notebookId: string) => Promise<void>;
  canDeleteNotebook: boolean;
  run: (intent: FolderIntent) => Promise<void>;
  onChangePaperConfirm: (notebook: SnapshotNotebook, template: PageTemplate, scope: PaperChangeScope) => void;
  onChangePaperApply: (notebook: SnapshotNotebook, template: PageTemplate, scope: PaperChangeScope) => void;
  onCancelPaperChange: () => void;
}) {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  let heading: string;
  let body: React.ReactNode;
  switch (dialog.kind) {
    case "name":
      heading = dialog.heading;
      body = <NameForm initial={dialog.initial} submit={dialog.submit} onCancel={onClose} onSubmit={(t) => void onSubmitName(t, dialog.folderId, dialog.parentId)} />;
      break;
    case "folder-menu":
      heading = nested ? folderLabel(folders, dialog.folder.folder_id) : dialog.folder.title;
      body = (
        <div className="dialog-actions vertical">
          <button
            className="btn"
            data-testid="action-new-notebook"
            onClick={() =>
              onOpen({
                kind: "select-paper",
                folderId: dialog.folder.folder_id,
                titleDefault: "Notebook",
              })
            }
          >
            New notebook
          </button>
          {nested && folderPath(folders, dialog.folder.folder_id).length < MAX_FOLDER_DEPTH && (
            <button className="btn" data-testid="action-new-subfolder" onClick={() => onOpen({ kind: "name", heading: "New subfolder", submit: "Create", initial: "Folder", folderId: null, parentId: dialog.folder.folder_id })}>New subfolder</button>
          )}
          {nested && <button className="btn" data-testid="action-move-folder" onClick={() => onOpen({ kind: "move-folder", folder: dialog.folder })}>Move folder</button>}
          <button
            className="btn"
            data-testid="action-rename"
            onClick={() => onOpen({ kind: "name", heading: "Rename folder", submit: "Save", initial: dialog.folder.title, folderId: dialog.folder.folder_id })}
          >
            Rename
          </button>
          <button className="btn" data-testid="action-delete" onClick={() => onOpen({ kind: "confirm-delete", folder: dialog.folder })}>
            Delete
          </button>
          <button className="btn subtle" onClick={onClose}>
            Cancel
          </button>
        </div>
      );
      break;
    case "move-folder":
      heading = `Move “${dialog.folder.title}” to`;
      body = (
        <div className="dialog-actions vertical">
          <button className="btn" data-testid="move-folder-home" onClick={() => void runNested({ type: "move_folder", folder_id: dialog.folder.folder_id })}>Home</button>
          <div className="picker">
            {moveTargets(folders, dialog.folder.folder_id).map((f) => (
              <button key={f.folder_id} className="btn" data-testid="move-folder-target" data-folder-id={f.folder_id} onClick={() => void runNested({ type: "move_folder", folder_id: dialog.folder.folder_id, parent_folder_id: f.folder_id })}>{folderLabel(folders, f.folder_id)}</button>
            ))}
          </div>
          <button className="btn subtle" onClick={onClose}>Cancel</button>
        </div>
      );
      break;
    case "notebook-menu": {
      const { notebook, folderId } = dialog;
      body = (
        <div className="dialog-actions vertical">
          <button
            className="btn"
            data-testid="action-rename-notebook"
            onClick={() =>
              onOpen({ kind: "notebook-name", heading: "Rename notebook", submit: "Save", initial: notebook.title, notebookId: notebook.notebook_id, folderId: null })
            }
          >
            Rename
          </button>
          <button className="btn" data-testid="action-change-paper" disabled={!canChangePaper} onClick={() => onOpen({ kind: "change-paper-select", notebook })}>
            Change paper
          </button>
          <button
            className="btn"
            data-testid="action-delete-notebook"
            disabled={!canDeleteNotebook}
            title={canDeleteNotebook ? undefined : "A library needs at least one notebook."}
            onClick={() => onOpen({ kind: "confirm-delete-notebook", notebook })}
          >
            Delete
          </button>
          {folderId === null ? (
            <button className="btn" data-testid="action-add-to-folder" onClick={() => onOpen({ kind: "pick", notebook, exclude: null })}>
              Add to folder
            </button>
          ) : (
            <>
              <button className="btn" data-testid="action-change-folder" onClick={() => onOpen({ kind: "pick", notebook, exclude: folderId })}>
                Change folder
              </button>
              <button
                className="btn"
                data-testid="action-remove-from-folder"
                onClick={() => void run({ type: "set_notebook_folder", notebook_id: notebook.notebook_id })}
              >
                Remove from folder
              </button>
            </>
          )}
          <button className="btn subtle" onClick={onClose}>
            Cancel
          </button>
        </div>
      );
      heading = notebook.title;
      break;
    }
    case "pick": {
      const choices = folders.filter((f) => f.folder_id !== dialog.exclude);
      heading = `Move “${dialog.notebook.title}” to`;
      body = (
        <div className="dialog-actions vertical">
          {choices.length === 0 ? (
            <p className="dialog-text">{dialog.exclude === null ? "No folders yet. Create one with + Folder." : "No other folder. Create one with + Folder."}</p>
          ) : (
            <div className="picker">
              {choices.map((f) => (
                <button
                  key={f.folder_id}
                  className="btn"
                  data-testid="pick-folder"
                  data-folder-id={f.folder_id}
                  onClick={() => void run({ type: "set_notebook_folder", notebook_id: dialog.notebook.notebook_id, folder_id: f.folder_id })}
                >
                  {nested ? folderLabel(folders, f.folder_id) : f.title}
                </button>
              ))}
            </div>
          )}
          <button className="btn subtle" onClick={onClose}>
            Cancel
          </button>
        </div>
      );
      break;
    }
    case "confirm-delete":
      heading = `Delete folder “${dialog.folder.title}”?`;
      body = (
        <>
          <p className="dialog-text">{nested ? "Its notebooks and subfolders move up one level. No notebook is deleted." : "Its notebooks move back to the main list. No notebook is deleted."}</p>
          <div className="dialog-actions">
            <button className="btn subtle" onClick={onClose}>
              Cancel
            </button>
            <button className="btn primary" data-testid="confirm-delete" onClick={() => void run({ type: "delete_folder", folder_id: dialog.folder.folder_id })}>
              Delete
            </button>
          </div>
        </>
      );
      break;
    case "select-paper":
      heading = "Select paper";
      body = (
        <div className="dialog-actions vertical" data-testid="select-paper">
          {PAGE_TEMPLATE_CHOICES.map((template) => (
            <button
              key={template}
              type="button"
              className="btn"
              data-testid={`paper-${template}`}
              onClick={() =>
                onOpen({
                  kind: "notebook-name",
                  heading: "New notebook",
                  submit: "Create",
                  initial: dialog.titleDefault,
                  notebookId: null,
                  folderId: dialog.folderId,
                  template,
                })
              }
            >
              {pageTemplateLabel(template)}
            </button>
          ))}
          <button type="button" className="btn subtle" data-testid="paper-cancel" onClick={onClose}>
            Cancel
          </button>
        </div>
      );
      break;
    case "notebook-name":
      heading = dialog.heading;
      body = (
        <NameForm
          initial={dialog.initial}
          submit={dialog.submit}
          inputTestId="notebook-name-input"
          onCancel={onClose}
          onSubmit={(t) => void onSubmitNotebook(t, dialog.notebookId, dialog.folderId, dialog.template)}
        />
      );
      break;
    case "confirm-delete-notebook":
      heading = `Delete notebook “${dialog.notebook.title}”?`;
      body = (
        <>
          <p className="dialog-text">This notebook and its pages are removed from the library. This cannot be undone here.</p>
          <div className="dialog-actions">
            <button className="btn subtle" onClick={onClose}>
              Cancel
            </button>
            <button className="btn primary" data-testid="confirm-delete-notebook" onClick={() => void onDeleteNotebook(dialog.notebook.notebook_id)}>
              Delete
            </button>
          </div>
        </>
      );
      break;
    case "change-paper-select":
      heading = "Change paper";
      body = (
        <div className="dialog-actions vertical" data-testid="change-paper">
          {PAGE_TEMPLATE_CHOICES.map((template) => (
            <button
              key={template}
              type="button"
              className="btn"
              data-testid={`paper-${template}`}
              onClick={() => onOpen({ kind: "change-paper-scope", notebook: dialog.notebook, template })}
            >
              {pageTemplateLabel(template)}
            </button>
          ))}
          <button type="button" className="btn subtle" data-testid="paper-cancel" onClick={onClose}>
            Cancel
          </button>
        </div>
      );
      break;
    case "change-paper-scope":
      heading = `Change paper to ${pageTemplateLabel(dialog.template)}`;
      body = (
        <div className="dialog-actions vertical" data-testid="change-paper-scope">
          <p className="dialog-text">Handwriting, text, and links stay on the page.</p>
          <button
            type="button"
            className="btn"
            data-testid="paper-this-page"
            onClick={() => onChangePaperConfirm(dialog.notebook, dialog.template, "this")}
          >
            This page
          </button>
          <button
            type="button"
            className="btn"
            data-testid="paper-all-pages"
            onClick={() => onChangePaperConfirm(dialog.notebook, dialog.template, "all")}
          >
            All pages
          </button>
          <button type="button" className="btn subtle" onClick={onClose}>
            Cancel
          </button>
        </div>
      );
      break;
    case "change-paper-confirm": {
      const all = dialog.scope === "all";
      heading = all
        ? `Change all ${dialog.notebook.pages.length} pages to ${pageTemplateLabel(dialog.template)}?`
        : `Change this page to ${pageTemplateLabel(dialog.template)}?`;
      body = (
        <>
          <p className="dialog-text">Handwriting, text, and links are not changed.</p>
          {dialog.customPages && (
            <p className="dialog-text" data-testid="change-paper-custom">
              At least one page is not a standard template. Its drawing stays; only the paper changes.
            </p>
          )}
          <div className="dialog-actions">
            <button className="btn subtle" onClick={onClose}>
              Cancel
            </button>
            <button
              className="btn primary"
              data-testid="confirm-change-paper"
              onClick={() => onChangePaperApply(dialog.notebook, dialog.template, dialog.scope)}
            >
              Change
            </button>
          </div>
        </>
      );
      break;
    }
    case "change-paper-progress":
      heading = `Changing paper ${dialog.done} of ${dialog.total}`;
      body = (
        <div className="dialog-actions vertical" data-testid="change-paper-progress">
          <p className="dialog-text">Already-changed pages stay changed if you cancel.</p>
          <button type="button" className="btn subtle" data-testid="cancel-paper-change" onClick={onCancelPaperChange}>
            Cancel
          </button>
        </div>
      );
      break;
  }
  const dialogTestId =
    dialog.kind === "notebook-name" ||
    dialog.kind === "select-paper" ||
    dialog.kind === "confirm-delete-notebook" ||
    dialog.kind === "notebook-menu" ||
    dialog.kind.startsWith("change-paper")
      ? "notebook-dialog"
      : "folder-dialog";
  return (
    <div className="dialog-scrim" onClick={onClose}>
      <div className="dialog" role="dialog" aria-modal="true" aria-label={heading} data-testid={dialogTestId} onClick={(e) => e.stopPropagation()}>
        <h2 className="dialog-heading">{heading}</h2>
        {body}
      </div>
    </div>
  );
}

function NameForm({
  initial,
  submit,
  onCancel,
  onSubmit,
  inputTestId = "folder-name-input",
}: {
  initial: string;
  submit: string;
  onCancel: () => void;
  onSubmit: (title: string) => void;
  inputTestId?: string;
}) {
  const [text, setText] = useState(initial);
  const [error, setError] = useState<string | null>(null);
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => {
    input.current?.select();
  }, []);
  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        const title = text.trim();
        try {
          validateTitle(title, "title");
        } catch (err) {
          setError(err instanceof ProtocolViolation ? "Enter a name of 1–96 characters." : String(err));
          return;
        }
        onSubmit(title);
      }}
    >
      <input
        ref={input}
        className="dialog-input"
        data-testid={inputTestId}
        aria-label="Name"
        value={text}
        maxLength={96}
        autoFocus
        onChange={(e) => {
          setText(e.target.value);
          setError(null);
        }}
      />
      {error && (
        <p className="dialog-text error-text" role="alert">
          {error}
        </p>
      )}
      <div className="dialog-actions">
        <button type="button" className="btn subtle" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" className="btn primary" data-testid="dialog-submit">
          {submit}
        </button>
      </div>
    </form>
  );
}
