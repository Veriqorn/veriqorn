import { useParams } from "@tanstack/react-router";
import { useArticle } from "@/hooks/use-articles";
import { ArticleView } from "@/components/articles/article-view";
import { ArrowLeft } from "lucide-react";
import { Link } from "@tanstack/react-router";

interface ArticlePageProps {
  projectId: string | null;
}

export function ArticlePage({ projectId }: ArticlePageProps) {
  const { slug } = useParams({ strict: false }) as { slug: string };
  const { article, loading } = useArticle(slug, projectId);

  if (loading) {
    return (
      <div className="flex items-center justify-center p-12">
        <div className="animate-spin rounded-full h-8 w-8 border-b-2 border-primary" />
      </div>
    );
  }

  if (!article) {
    return (
      <div className="kb-page">
        <p className="text-muted-foreground">Article not found.</p>
        <Link
          to="/articles"
          className="mt-2 inline-flex items-center gap-1 text-sm text-primary"
        >
          <ArrowLeft size={14} />
          Back to articles
        </Link>
      </div>
    );
  }

  return (
    <div className="kb-page">
      <Link
        to="/articles"
        className="mb-4 inline-flex items-center gap-1 text-sm text-muted-foreground transition hover:text-foreground"
      >
        <ArrowLeft size={14} />
        All articles
      </Link>

      <ArticleView article={article} />
    </div>
  );
}
