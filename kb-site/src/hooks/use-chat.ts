import { useState, useEffect, useCallback, useRef } from "react";
import { api, API_URL, errorMessage } from "@/lib/api-client";

const CONVERSATIONS = "/api/v1/chat/conversations";

export interface ChatConversation {
  id: number;
  title: string;
  updatedAt: string;
  createdAt: string;
}

export interface ChatMessage {
  id: number;
  role: string;
  content: string;
  codeReferences: Array<{
    filePath: string;
    snippet: string;
    repositoryId?: string;
    relevanceScore?: number;
  }> | null;
  model: string | null;
  createdAt: string;
}

export interface ChatConversationDetail {
  id: number;
  title: string;
  messages: ChatMessage[];
}

export function useConversations() {
  const [conversations, setConversations] = useState<ChatConversation[]>([]);
  const [loading, setLoading] = useState(false);

  const refresh = useCallback(() => {
    setLoading(true);
    api
      .get<ChatConversation[]>(CONVERSATIONS)
      .then(setConversations)
      .catch(() => setConversations([]))
      .finally(() => setLoading(false));
  }, []);

  useEffect(() => {
    refresh();
  }, [refresh]);

  return { conversations, loading, refresh };
}

export function useConversation(id: number | null) {
  const [detail, setDetail] = useState<ChatConversationDetail | null>(null);
  const [loading, setLoading] = useState(false);
  const currentIdRef = useRef(id);
  currentIdRef.current = id;

  const refresh = useCallback((targetId?: number) => {
    const fetchId = targetId ?? currentIdRef.current;
    if (!fetchId) return;
    setLoading(true);
    api
      .get<ChatConversationDetail>(`${CONVERSATIONS}/${fetchId}`)
      .then((data) => {
        // Only update if we're still looking at this conversation
        if (currentIdRef.current === fetchId) {
          setDetail(data);
        }
      })
      .catch(() => {
        if (currentIdRef.current === fetchId) {
          setDetail(null);
        }
      })
      .finally(() => setLoading(false));
  }, []);

  useEffect(() => {
    // Clear stale data immediately when switching
    setDetail(null);
    if (id) {
      refresh(id);
    }
  }, [id, refresh]);

  return { detail, loading, refresh };
}

export function useStreamMessage() {
  const [isStreaming, setIsStreaming] = useState(false);
  const abortRef = useRef<AbortController | null>(null);

  const send = useCallback(
    async (
      conversationId: number,
      content: string,
      projectId: string | null,
      onChunk: (text: string) => void,
      onDone: (message: ChatMessage) => void,
      // `refused` means that the question was not stored.
      onError: (error: string, refused?: boolean) => void,
    ) => {
      setIsStreaming(true);
      abortRef.current = new AbortController();

      try {
        const response = await fetch(
          `${API_URL}${CONVERSATIONS}/${conversationId}/message-streams`,
          {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            credentials: "include",
            // With a project, the answer comes from its articles.
            body: JSON.stringify({ content, projectId }),
            signal: abortRef.current.signal,
          },
        );

        if (!response.ok || !response.body) {
          onError(await errorMessage(response), true);
          return;
        }

        const reader = response.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        let gotDone = false;

        const processBuffer = () => {
          const parts = buffer.split("\n\n");
          buffer = parts.pop() || "";

          for (const part of parts) {
            const trimmed = part.trim();
            if (!trimmed.startsWith("data: ")) continue;
            try {
              const event = JSON.parse(trimmed.slice(6));
              if (event.type === "chunk") onChunk(event.content);
              else if (event.type === "done") { onDone(event.message); gotDone = true; }
              else if (event.type === "error") { onError(event.message); gotDone = true; }
            } catch {
              /* skip malformed */
            }
          }
        };

        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          processBuffer();
          if (gotDone) break;
        }

        // Process any remaining data in buffer
        if (!gotDone && buffer.trim()) {
          buffer += "\n\n";
          processBuffer();
        }
      } catch (error: unknown) {
        if (error instanceof Error && error.name !== "AbortError") {
          onError(error.message || "Stream failed");
        }
      } finally {
        setIsStreaming(false);
        abortRef.current = null;
      }
    },
    [],
  );

  const abort = useCallback(() => {
    abortRef.current?.abort();
  }, []);

  return { send, abort, isStreaming };
}
