import { useState, type ReactNode } from "react";
import { Link, useRouterState } from "@tanstack/react-router";
import {
  FileText,
  MessageSquare,
  Home,
  ChevronDown,
  ChevronRight,
  LogOut,
  UserRound,
} from "lucide-react";
import { useArticles, type KbArticleListItem } from "@/hooks/use-articles";
import { cn } from "@/lib/utils";
import { useAuth } from "@/hooks/use-auth";

interface KbSidebarProps {
  projectId: string | null;
}

const CATEGORY_LABELS: Record<string, string> = {
  overview: "Overview",
  modules: "Modules",
  api: "API",
  "data-models": "Data Models",
  "business-logic": "Business Logic",
  integrations: "Integrations",
};

export function KbSidebar({ projectId }: KbSidebarProps) {
  const { logout, user } = useAuth();
  const { articles } = useArticles(projectId);
  const pathname = useRouterState({
    select: (s) => s.location.pathname,
  });

  const grouped = new Map<string, KbArticleListItem[]>();
  for (const article of articles) {
    const list = grouped.get(article.category) || [];
    list.push(article);
    grouped.set(article.category, list);
  }

  // The server lists articles in their order, so the categories are too.
  const categories = [...grouped.keys()];

  return (
    <aside className="kb-sidebar">
      <nav className="kb-sidebar__nav">
        <SidebarLink to="/" icon={<Home size={16} />} active={pathname === "/"}>
          Home
        </SidebarLink>

        <SidebarLink
          to="/articles"
          icon={<FileText size={16} />}
          active={pathname === "/articles"}
        >
          Articles
        </SidebarLink>

        {categories.length > 0 ? (
          <div className="ml-2 flex flex-col gap-0.5">
            {categories.map((category) => (
              <CategoryGroup
                key={category}
                category={category}
                articles={grouped.get(category)!}
                currentPath={pathname}
              />
            ))}
          </div>
        ) : null}

        <div className="kb-sidebar__separator" />

        <SidebarLink
          to="/chat"
          icon={<MessageSquare size={16} />}
          active={pathname === "/chat"}
        >
          AI Chat
        </SidebarLink>
      </nav>
      {user ? (
        <button className="kb-sidebar__profile" onClick={logout} title="Log out">
          <span className="kb-sidebar__profile-icon"><UserRound size={16} /></span>
          <span className="kb-sidebar__profile-copy">
            <strong>{user.name}</strong>
            <small>{user.role}</small>
          </span>
          <LogOut className="kb-sidebar__profile-logout" size={15} />
        </button>
      ) : null}
    </aside>
  );
}

function SidebarLink({
  to,
  icon,
  active,
  children,
}: {
  to: string;
  icon: ReactNode;
  active: boolean;
  children: ReactNode;
}) {
  return (
    <Link
      to={to}
      className={cn(
        "kb-sidebar__link",
        active ? "kb-sidebar__link--active" : "kb-sidebar__link--idle",
      )}
    >
      {icon}
      {children}
    </Link>
  );
}

function CategoryGroup({
  category,
  articles,
  currentPath,
}: {
  category: string;
  articles: KbArticleListItem[];
  currentPath: string;
}) {
  const label = CATEGORY_LABELS[category] || category;
  const hasActiveArticle = articles.some(
    (a) => currentPath === `/articles/${a.slug}`,
  );
  const [expanded, setExpanded] = useState(hasActiveArticle);

  return (
    <div>
      <button
        onClick={() => setExpanded(!expanded)}
        className={cn(
          "kb-sidebar__group",
          hasActiveArticle
            ? "kb-sidebar__group--active"
            : "kb-sidebar__group--idle",
        )}
      >
        {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
        {label}
        <span className="ml-auto text-xs opacity-40">{articles.length}</span>
      </button>

      {expanded ? (
        <div className="ml-4 flex flex-col gap-0.5">
          {articles.map((article) => {
            const isActive = currentPath === `/articles/${article.slug}`;
            return (
              <Link
                key={article.id}
                to="/articles/$slug"
                params={{ slug: article.slug }}
                className={cn(
                  "kb-sidebar__article-link",
                  isActive
                    ? "kb-sidebar__article-link--active"
                    : "kb-sidebar__article-link--idle",
                )}
                title={article.title}
              >
                {article.title}
              </Link>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}
