import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { LogicalSize, getCurrentWindow } from "@tauri-apps/api/window";
import * as api from "./api";
import { extractTagsFromContent } from "./utils/tags";
import { applyTagSuggestion, getTagSuggestions } from "./utils/tagSuggestions";

const TAG_COLORS = ["0", "1", "2", "3", "4"] as const;
function tagColorIndex(tag: string, allTags: string[]): string {
  const i = allTags.indexOf(tag);
  return TAG_COLORS[i % TAG_COLORS.length];
}

export default function QuickCapture() {
  const [thought, setThought] = useState("");
  const [saveStatus, setSaveStatus] = useState<"idle" | "success">("idle");
  const [tagSuggestionIndex, setTagSuggestionIndex] = useState(0);
  const [allTags, setAllTags] = useState<string[]>([]);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const cardRef = useRef<HTMLDivElement>(null);
  const draftVersion = useRef(0);
  const closeTimer = useRef<number>();

  const focusInput = useCallback(() => {
    textareaRef.current?.focus({ preventScroll: true });
  }, []);

  const updateDraft = useCallback((value: string) => {
    draftVersion.current++;
    if (closeTimer.current !== undefined) {
      window.clearTimeout(closeTimer.current);
      closeTimer.current = undefined;
      setSaveStatus("idle");
    }
    setThought(value);
    setTagSuggestionIndex(0);
  }, []);

  const clearDraft = useCallback(() => {
    // Commit the empty textarea before the WebView hides or receives the next keystroke.
    flushSync(() => updateDraft(""));
  }, [updateDraft]);

  const close = useCallback(() => {
    clearDraft();
    // WebView2 can restore the last focused element before the activation event arrives.
    focusInput();
    void getCurrentWindow().hide();
  }, [clearDraft, focusInput]);

  useEffect(() => {
    const win = getCurrentWindow();
    // Restore the input as soon as the document gets keyboard focus, before any IPC.
    window.addEventListener("focus", focusInput);
    const activated = win.listen("quick_capture_activated", () => {
      if (closeTimer.current !== undefined) clearDraft();
      focusInput();
    });

    // The first visible frame and native focus can arrive in either order.
    // Share their refresh, but re-read if a thought changes during the request.
    let frame = 0;
    let pending = false;
    let changed = false;
    let disposed = false;
    const refreshTags = () => {
      if (disposed || pending) return;
      pending = true;
      frame = requestAnimationFrame(async () => {
        changed = false;
        try {
          const tags = await api.listTagMetadata();
          if (disposed || changed) return;
          setAllTags((prev) =>
            prev.length === tags.length && tags.every((tag, i) => tag.name === prev[i])
              ? prev
              : tags.map((tag) => tag.name)
          );
        } catch (error) {
          console.warn("快速录入标签刷新失败", error);
        } finally {
          pending = false;
          if (changed) refreshTags();
        }
      });
    };
    const updated = api.onThoughtUpdated(() => {
      changed = true;
      refreshTags();
    });
    const focused = win.onFocusChanged(({ payload }) => {
      if (payload) {
        focusInput();
        refreshTags();
      }
    });
    refreshTags();
    return () => {
      disposed = true;
      cancelAnimationFrame(frame);
      window.clearTimeout(closeTimer.current);
      window.removeEventListener("focus", focusInput);
      for (const listener of [activated, updated, focused]) {
        void listener.then((unlisten) => unlisten());
      }
    };
  }, [clearDraft, focusInput]);

  // Global Escape listener — catches Esc even when textarea is not focused.
  // Necessary on Windows where focus timing can differ from macOS.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      if (e.key === "Escape") close();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [close]);

  // Resize window height to exactly fit the card content.
  // Width is fixed at 580px (matching the window config), so only height needs adjusting.
  useEffect(() => {
    const card = cardRef.current;
    if (!card) return;

    const win = getCurrentWindow();
    let lastHeight = 0;
    // The observer covers both the first visible layout and subsequent tag-row changes.
    const ro = new ResizeObserver(([entry]) => {
      const height = Math.ceil(entry.borderBoxSize?.[0]?.blockSize ?? card.getBoundingClientRect().height);
      if (height <= 0 || height === lastHeight) return;
      lastHeight = height;
      void win.setSize(new LogicalSize(580, height)).then(() => win.center());
    });
    ro.observe(card);
    return () => ro.disconnect();
  }, []);

  const submit = async () => {
    if (!thought.trim()) return;
    const version = draftVersion.current;
    const tags = extractTagsFromContent(thought);
    await api.createThought({ content: thought.trim(), tags, source: "quick_input" });
    // A late save must never close a newer draft.
    if (version !== draftVersion.current) return;
    setSaveStatus("success");
    window.clearTimeout(closeTimer.current);
    closeTimer.current = window.setTimeout(close, 700);
  };

  const tagSuggestionState = useMemo(
    () => getTagSuggestions(thought, allTags, tagSuggestionIndex),
    [thought, allTags, tagSuggestionIndex]
  );
  const { hashMatch, prefix, suggestions, selectedIndex } = tagSuggestionState;

  const applySuggestion = (tag: string) => {
    updateDraft(applyTagSuggestion(thought, tag));
    focusInput();
  };

  return (
    <div className="qc-root">
      <div className="qc-card" ref={cardRef}>
        <div className="qc-header" data-tauri-drag-region>
          <span className="qc-title" data-tauri-drag-region>OneThought</span>
          <button type="button" className="qc-close" onClick={close}>×</button>
        </div>

        <div className="qc-body">
          <textarea
            ref={textareaRef}
            autoFocus
            className="qc-textarea"
            value={thought}
            placeholder="输入想法，# 添加标签..."
            onChange={(e) => updateDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing) return;
              if (e.key === "ArrowDown" && suggestions.length > 0) {
                e.preventDefault();
                setTagSuggestionIndex((i) => (i + 1) % suggestions.length);
                return;
              }
              if (e.key === "ArrowUp" && suggestions.length > 0) {
                e.preventDefault();
                setTagSuggestionIndex((i) => (i - 1 + suggestions.length) % suggestions.length);
                return;
              }
              if (e.key === " " && hashMatch && prefix) {
                e.preventDefault();
                const before = thought.replace(/#[^\s#]*$/u, "");
                updateDraft(before + "#" + prefix + " ");
                return;
              }
              if (e.key === "Enter") {
                if (hashMatch && suggestions.length > 0 && suggestions[selectedIndex]) {
                  e.preventDefault();
                  applySuggestion(suggestions[selectedIndex]);
                } else if (e.shiftKey) {
                  // allow newline
                } else {
                  e.preventDefault();
                  void submit();
                }
              }
            }}
          />

          {suggestions.length > 0 && (
            <div className="qc-tag-suggestions" role="listbox">
              {suggestions.map((tag, i) => (
                <button
                  key={tag}
                  type="button"
                  role="option"
                  className={`qc-tag-chip ${i === selectedIndex ? "selected" : ""}`}
                  data-color={tagColorIndex(tag, allTags)}
                  onClick={() => applySuggestion(tag)}
                >
                  #{tag}
                </button>
              ))}
            </div>
          )}
        </div>

        <div className="qc-footer">
          <span className="qc-hint">Enter 保存 · Shift+Enter 换行 · Esc 关闭</span>
          <button
            type="button"
            className={`qc-save-btn ${saveStatus === "success" ? "success" : ""}`}
            onClick={() => void submit()}
          >
            {saveStatus === "success" ? "✓ 已保存" : "保存"}
          </button>
        </div>
      </div>
    </div>
  );
}
