import { Outlet } from "@tanstack/react-router";
import { KbHeader } from "./kb-header";
import { KbSidebar } from "./kb-sidebar";

interface KbLayoutProps {
  projectId: string | null;
}

export function KbLayout({ projectId }: KbLayoutProps) {
  return (
    <div className="flex min-h-screen flex-col">
      <KbHeader projectId={projectId} />
      <div className="flex flex-1">
        <KbSidebar projectId={projectId} />
        <main className="flex-1 overflow-auto">
          <Outlet />
        </main>
      </div>
    </div>
  );
}
