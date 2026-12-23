import { useState, useRef, useEffect } from "react";
import { Plus, Send, Trash2, MessageSquare } from "lucide-react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { api } from "@/lib/api-client";
import {
  useConversations,
  useConversation,
  useStreamMessage,
  type ChatMessage,
} from "@/hooks/use-chat";
import { cn } from "@/lib/utils";

interface ChatPanelProps {
  projectId: string | null;
}

export function ChatPanel({ projectId }: ChatPanelProps) {
  const [activeId, setActiveId] = useState<number | null>(null);
  const [input, setInput] = useState("");
  const [streams, setStreams] = useState<Record<number, string>>({});
  const [streamingIds, setStreamingIds] = useState<Set<number>>(new Set());
  const messagesEndRef = useRef<HTMLDivElement>(null);

  const { conversations, refresh: refreshList } = useConversations();
  const { detail, refresh: refreshDetail } = useConversation(activeId);
  const { send } = useStreamMessage();

  const activeStreaming = activeId ? streamingIds.has(activeId) : false;
  const activeStreamContent = activeId ? streams[activeId] || "" : "";

  useEffect(() => {
    messagesEndRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [detail?.messages, activeStreamContent]);

  const [error, setError] = useState<string | null>(null);

  const handleNewChat = async () => {
    try {
      setError(null);
      const res = await api.post<{ id: number }>("/api/v1/chat/conversations");
      setActiveId(res.id);
      refreshList();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : "Failed to create chat");
    }
  };

  const handleDelete = async (id: number) => {
    try {
      await api.delete(`/api/v1/chat/conversations/${id}`);
      if (activeId === id) setActiveId(null);
      refreshList();
    } catch {
      // ignore
    }
  };

  const [pendingMessages, setPendingMessages] = useState<Record<number, string>>(
    {},
  );

  const handleSend = async () => {
    if (!input.trim() || !activeId) return;
    const convId = activeId;
    if (streamingIds.has(convId)) return;

    const content = input.trim();
    setInput("");
    setError(null);

    setPendingMessages((prev) => ({ ...prev, [convId]: content }));
    setStreamingIds((prev) => new Set(prev).add(convId));
    setStreams((prev) => ({ ...prev, [convId]: "" }));

    send(
      convId,
      content,
      projectId,
      (chunk) => {
        setStreams((prev) => ({ ...prev, [convId]: (prev[convId] || "") + chunk }));
      },
      () => {
        setStreams((prev) => {
          const next = { ...prev };
          delete next[convId];
          return next;
        });
        setStreamingIds((prev) => {
          const next = new Set(prev);
          next.delete(convId);
          return next;
        });
        setPendingMessages((prev) => {
          const next = { ...prev };
          delete next[convId];
          return next;
        });
        refreshDetail(convId);
        refreshList();
      },
      (err, refused) => {
        setError(err);
        if (refused) setInput(content);
        setStreams((prev) => {
          const next = { ...prev };
          delete next[convId];
          return next;
        });
        setStreamingIds((prev) => {
          const next = new Set(prev);
          next.delete(convId);
          return next;
        });
        setPendingMessages((prev) => {
          const next = { ...prev };
          delete next[convId];
          return next;
        });
        refreshDetail(convId);
        refreshList();
      },
    );
  };

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      void handleSend();
    }
  };

  const messages = detail?.messages || [];
  const activePending = activeId ? pendingMessages[activeId] : undefined;

  return (
    <div className="kb-chat">
      <div className="kb-chat__sidebar">
        <div className="kb-chat__sidebar-header">
          <button onClick={handleNewChat} className="kb-chat__new">
            <Plus size={14} />
            New Chat
          </button>
        </div>

        <div className="flex-1 overflow-y-auto">
          {conversations.map((conv) => (
            <div
              key={conv.id}
              onClick={() => setActiveId(conv.id)}
              className={cn(
                "group kb-chat__conversation",
                activeId === conv.id && "kb-chat__conversation--active",
              )}
            >
              {streamingIds.has(conv.id) ? (
                <span className="h-3.5 w-3.5 shrink-0 rounded-full bg-blue-400 animate-pulse" />
              ) : (
                <MessageSquare size={14} className="shrink-0 text-muted-foreground" />
              )}
              <div className="min-w-0 flex-1">
                <div className="truncate text-sm">{conv.title}</div>
                <div className="text-xs text-muted-foreground">
                  {streamingIds.has(conv.id)
                    ? "Generating..."
                    : new Date(conv.updatedAt).toLocaleString()}
                </div>
              </div>
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  void handleDelete(conv.id);
                }}
                className="kb-chat__delete group-hover:opacity-100"
              >
                <Trash2 size={14} />
              </button>
            </div>
          ))}
        </div>
      </div>

      <div className="kb-chat__main">
        {error ? (
          <div className="mx-4 mt-4 rounded-2xl border border-red-200 bg-red-50 p-3 text-sm text-red-600">
            {error}
            <button onClick={() => setError(null)} className="ml-2 underline">
              dismiss
            </button>
          </div>
        ) : null}
        {!activeId ? (
          <div className="flex flex-1 items-center justify-center text-muted-foreground">
            <div className="kb-chat__empty">
              <MessageSquare size={48} className="mx-auto mb-4 opacity-20" />
              <p>Ask questions about your product</p>
              <button onClick={handleNewChat} className="kb-chat__empty-action">
                Start a Chat
              </button>
            </div>
          </div>
        ) : (
          <>
            <div className="flex-1 space-y-4 overflow-y-auto p-5">
              {messages.map((msg) => (
                <MessageBubble key={msg.id} message={msg} />
              ))}
              {activePending ? (
                <MessageBubble
                  message={{
                    id: -2,
                    role: "user",
                    content: activePending,
                    codeReferences: null,
                    model: null,
                    createdAt: "",
                  }}
                />
              ) : null}
              {activeStreamContent ? (
                <MessageBubble
                  message={{
                    id: -1,
                    role: "assistant",
                    content: activeStreamContent,
                    codeReferences: null,
                    model: null,
                    createdAt: "",
                  }}
                />
              ) : null}
              {activePending && !activeStreamContent ? (
                <div className="flex justify-start">
                  <div className="rounded-2xl border border-border/60 bg-white/90 px-4 py-3 shadow-sm">
                    <div className="flex items-center gap-2 text-sm text-muted-foreground">
                      <span className="h-2 w-2 rounded-full bg-blue-400 animate-pulse" />
                      Thinking...
                    </div>
                  </div>
                </div>
              ) : null}
              <div ref={messagesEndRef} />
            </div>

            <div className="border-t border-border/60 bg-white/60 p-4 backdrop-blur">
              <div className="flex gap-2">
                <textarea
                  value={input}
                  onChange={(e) => setInput(e.target.value)}
                  onKeyDown={handleKeyDown}
                  placeholder="Ask about your product... (Ctrl+Enter)"
                  rows={1}
                  disabled={activeStreaming}
                  className="flex-1 resize-none rounded-2xl border border-input bg-background px-4 py-3 text-sm focus:outline-none focus:ring-2 focus:ring-ring disabled:opacity-50"
                />
                {activeStreaming ? (
                  <div className="flex items-center gap-2 px-3 py-2 text-xs text-muted-foreground">
                    <span className="h-2 w-2 rounded-full bg-blue-400 animate-pulse" />
                    Generating...
                  </div>
                ) : (
                  <button
                    onClick={() => {
                      void handleSend();
                    }}
                    disabled={!input.trim()}
                    className="rounded-2xl bg-primary px-4 py-3 text-sm text-primary-foreground shadow-sm transition hover:bg-primary/90 disabled:opacity-50"
                  >
                    <Send size={16} />
                  </button>
                )}
              </div>
            </div>
          </>
        )}
      </div>
    </div>
  );
}

function MessageBubble({ message }: { message: ChatMessage }) {
  const isUser = message.role === "user";

  return (
    <div className={cn("flex", isUser ? "justify-end" : "justify-start")}>
      <div
        className={cn(
          "max-w-[80%] rounded-[1.4rem] px-4 py-3 shadow-sm",
          isUser
            ? "bg-slate-900 text-white"
            : "border border-border/60 bg-white/92 text-foreground",
        )}
      >
        <div
          className={cn(
            "prose prose-sm max-w-none text-sm",
            isUser && "prose-invert",
          )}
        >
          <ReactMarkdown remarkPlugins={[remarkGfm]}>
            {message.content}
          </ReactMarkdown>
        </div>

        {!isUser && message.codeReferences && message.codeReferences.length > 0 ? (
          <div className="mt-2 space-y-1 border-t border-border/30 pt-2">
            {message.codeReferences.map((ref, i) => (
              <details key={i} className="text-xs">
                <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
                  {ref.filePath}
                  {ref.relevanceScore != null ? (
                    <span className="ml-1 opacity-60">
                      ({Math.round(ref.relevanceScore * 100)}%)
                    </span>
                  ) : null}
                </summary>
                <pre className="mt-1 overflow-x-auto rounded bg-background p-2 text-xs">
                  <code>{ref.snippet}</code>
                </pre>
              </details>
            ))}
          </div>
        ) : null}
      </div>
    </div>
  );
}
