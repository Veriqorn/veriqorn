import {
  Outlet,
  createRootRoute,
  createRoute,
  createRouter,
} from "@tanstack/react-router";
import { useEffect } from "react";
import { KbHeader } from "@/components/layout/kb-header";
import { KbSidebar } from "@/components/layout/kb-sidebar";
import { useAuth } from "@/hooks/use-auth";
import { resolveKbProjectId } from "@/lib/project-id";
import { HomePage } from "@/pages/home-page";
import { ArticlesPage } from "@/pages/articles-page";
import { ArticlePage } from "@/pages/article-page";
import { ChatPage } from "@/pages/chat-page";
import { LoginPage } from "@/pages/login-page";

function AuthenticatedLayout() {
  const { loading, user } = useAuth();
  const projectId = resolveKbProjectId();

  useEffect(() => {
    if (!loading && !user) {
      window.location.href = "/login";
    }
  }, [loading, user]);

  if (loading) {
    return (
      <div className="kb-loading-shell">
        <div className="kb-loading-card">
          <div className="kb-loading-orb" />
          <p>Restoring your knowledge workspace...</p>
        </div>
      </div>
    );
  }

  if (!user) {
    return null;
  }

  return (
    <div className="kb-app-shell">
      <KbHeader projectId={projectId} />
      <div className="kb-shell-grid">
        <KbSidebar projectId={projectId} />
        <main className="kb-main-pane">
          <Outlet />
        </main>
      </div>
    </div>
  );
}

const rootRoute = createRootRoute({
  component: () => <Outlet />,
});

const loginRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/login",
  component: LoginPage,
});

const authenticatedRoute = createRoute({
  getParentRoute: () => rootRoute,
  id: "authenticated",
  component: AuthenticatedLayout,
});

const homeRoute = createRoute({
  getParentRoute: () => authenticatedRoute,
  path: "/",
  component: () => <HomePage projectId={resolveKbProjectId()} />,
});

const articlesRoute = createRoute({
  getParentRoute: () => authenticatedRoute,
  path: "/articles",
  component: () => <ArticlesPage projectId={resolveKbProjectId()} />,
});

const articleRoute = createRoute({
  getParentRoute: () => authenticatedRoute,
  path: "/articles/$slug",
  component: () => <ArticlePage projectId={resolveKbProjectId()} />,
});

const chatRoute = createRoute({
  getParentRoute: () => authenticatedRoute,
  path: "/chat",
  component: () => <ChatPage projectId={resolveKbProjectId()} />,
});

const routeTree = rootRoute.addChildren([
  loginRoute,
  authenticatedRoute.addChildren([
    homeRoute,
    articlesRoute,
    articleRoute,
    chatRoute,
  ]),
]);

export const router = createRouter({ routeTree });

declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}
