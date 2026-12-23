import { ChatPanel } from "@/components/chat/chat-panel";

interface ChatPageProps {
  projectId: string | null;
}

export function ChatPage({ projectId }: ChatPageProps) {
  return <ChatPanel projectId={projectId} />;
}
