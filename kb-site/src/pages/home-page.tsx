import { BookOpen, MessageSquare, FileText } from "lucide-react";
import { Link } from "@tanstack/react-router";
import { useArticles } from "@/hooks/use-articles";

interface HomePageProps {
  projectId: string | null;
}

export function HomePage({ projectId }: HomePageProps) {
  const { articles, loading } = useArticles(projectId);
  const recentArticles = articles.slice(0, 8);

  return (
    <div className="kb-page kb-home">
      <section className="kb-hero">
        <div>
          <div className="kb-chip">Stakeholder-facing workspace</div>
          <h1 className="kb-hero__title">
            Start with the product story, not the raw test output.
          </h1>
          <p className="kb-hero__copy">
            The knowledge base converts repository evidence into readable
            explanations for operations, product, support, and customer-facing
            teams.
          </p>
        </div>
        <div className="kb-hero__stats">
          <div className="kb-stat">
            <span className="kb-stat__value">{articles.length}</span>
            <span className="kb-stat__label">articles available</span>
          </div>
          <div className="kb-stat">
            <span className="kb-stat__value">{projectId ?? "?"}</span>
            <span className="kb-stat__label">active project scope</span>
          </div>
        </div>
      </section>

      <section className="kb-card-grid">
        <Link to="/articles" className="kb-feature-card">
          <FileText size={24} className="mt-0.5 text-primary" />
          <div>
            <h2 className="kb-feature-card__title">Browse Articles</h2>
            <p className="kb-feature-card__copy">
              {articles.length} articles generated from your codebase
            </p>
          </div>
        </Link>

        <Link to="/chat" className="kb-feature-card">
          <MessageSquare size={24} className="mt-0.5 text-primary" />
          <div>
            <h2 className="kb-feature-card__title">Ask AI</h2>
            <p className="kb-feature-card__copy">
              Ask questions about your product and get instant answers
            </p>
          </div>
        </Link>
      </section>

      {recentArticles.length > 0 ? (
        <section className="kb-section">
          <div className="kb-section__header">
            <h2 className="kb-section__title">Recent Articles</h2>
            <p className="kb-section__copy">
              Fast access to the latest generated business documentation.
            </p>
          </div>
          <div className="grid gap-3 sm:grid-cols-2">
            {recentArticles.map((article) => (
              <Link
                key={article.id}
                to="/articles/$slug"
                params={{ slug: article.slug }}
                className="kb-article-teaser"
              >
                <BookOpen size={14} className="shrink-0 text-muted-foreground" />
                <span className="truncate">{article.title}</span>
              </Link>
            ))}
          </div>
        </section>
      ) : null}

      {!loading && articles.length === 0 ? (
        <div className="kb-empty-state">
          <BookOpen size={40} className="mx-auto mb-3 text-muted-foreground/40" />
          <p className="text-muted-foreground">
            No documentation generated yet.
          </p>
          <p className="mt-1 text-sm text-muted-foreground">
            Ask your admin to index the product and generate articles.
          </p>
        </div>
      ) : null}
    </div>
  );
}
