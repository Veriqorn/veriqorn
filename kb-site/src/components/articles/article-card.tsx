import { Link } from "@tanstack/react-router";
import { FileText } from "lucide-react";
import type { KbArticleListItem } from "@/hooks/use-articles";

const CATEGORY_LABELS: Record<string, string> = {
  overview: "Overview",
  modules: "Modules",
  api: "API",
  "data-models": "Data Models",
  "business-logic": "Business Logic",
  integrations: "Integrations",
};

export function ArticleCard({ article }: { article: KbArticleListItem }) {
  const categoryLabel =
    CATEGORY_LABELS[article.category] || article.category;

  return (
    <Link
      to="/articles/$slug"
      params={{ slug: article.slug }}
      className="group kb-article-card"
    >
      <div className="flex items-start gap-2">
        <FileText
          size={16}
          className="mt-0.5 shrink-0 text-muted-foreground transition group-hover:text-primary"
        />
        <h3 className="text-sm font-medium leading-snug transition group-hover:text-primary">
          {article.title}
        </h3>
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <span className="kb-tag">{categoryLabel}</span>
        <span className="text-xs text-muted-foreground">
          Updated {new Date(article.generatedAt).toLocaleDateString("en-US", {
            month: "short",
            day: "numeric",
            hour: "2-digit",
            minute: "2-digit",
          })}
        </span>
      </div>
    </Link>
  );
}
