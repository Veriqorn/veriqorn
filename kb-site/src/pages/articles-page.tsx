import { useArticles } from "@/hooks/use-articles";
import { ArticleCard } from "@/components/articles/article-card";
import { FileText } from "lucide-react";

interface ArticlesPageProps {
  projectId: string | null;
}

const CATEGORY_LABELS: Record<string, string> = {
  overview: "Overview",
  modules: "Modules",
  api: "API Endpoints",
  "data-models": "Data Models",
  "business-logic": "Business Logic",
  integrations: "Integrations",
};

export function ArticlesPage({ projectId }: ArticlesPageProps) {
  const { articles, loading } = useArticles(projectId);

  if (loading) {
    return (
      <div className="flex items-center justify-center p-12">
        <div className="animate-spin rounded-full h-8 w-8 border-b-2 border-primary" />
      </div>
    );
  }

  const grouped = new Map<string, typeof articles>();
  for (const article of articles) {
    const list = grouped.get(article.category) || [];
    list.push(article);
    grouped.set(article.category, list);
  }

  // The server lists articles in their order, so the categories are too.
  const categories = [...grouped.keys()];

  return (
    <div className="kb-page">
      <div className="kb-section__header">
        <h1 className="kb-section__title">Articles</h1>
        <p className="kb-section__copy">
          Structured documentation generated from the current product evidence.
        </p>
      </div>

      {articles.length === 0 ? (
        <div className="kb-empty-state">
          <FileText size={40} className="mx-auto mb-3 text-muted-foreground/40" />
          <p className="text-muted-foreground">No articles generated yet.</p>
        </div>
      ) : (
        <div className="space-y-8">
          {categories.map((category) => (
            <section className="kb-section" key={category}>
              <h2 className="mb-3 text-lg font-semibold text-foreground">
                {CATEGORY_LABELS[category] || category}
              </h2>
              <div className="grid gap-3 sm:grid-cols-2">
                {grouped.get(category)!.map((article) => (
                  <ArticleCard key={article.id} article={article} />
                ))}
              </div>
            </section>
          ))}
        </div>
      )}
    </div>
  );
}
