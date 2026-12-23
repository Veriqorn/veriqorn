import { useState, useEffect, useCallback } from "react";
import { api } from "@/lib/api-client";

export interface KbArticleListItem {
  id: number;
  slug: string;
  title: string;
  category: string;
  order: number;
  generatedAt: string;
}

export interface KbArticleDetail {
  id: number;
  slug: string;
  title: string;
  content: string;
  category: string;
  order: number;
  generatedAt: string;
  indexVersion: string | null;
  metadata: Record<string, unknown>;
}

export interface KbCategory {
  category: string;
  articleCount: number;
}

export function useArticles(projectId: string | null) {
  const [articles, setArticles] = useState<KbArticleListItem[]>([]);
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    if (!projectId) return;
    setLoading(true);
    api
      .get<KbArticleListItem[]>(`/api/v1/projects/${encodeURIComponent(projectId)}/kb/articles`)
      .then(setArticles)
      .catch(() => setArticles([]))
      .finally(() => setLoading(false));
  }, [projectId]);

  return { articles, loading };
}

export function useArticle(slug: string | null, projectId: string | null) {
  const [article, setArticle] = useState<KbArticleDetail | null>(null);
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    if (!slug || !projectId) return;
    setLoading(true);
    api
      .get<KbArticleDetail | null>(
        `/api/v1/projects/${projectId}/kb/articles/${encodeURIComponent(slug)}`,
      )
      .then(setArticle)
      .catch(() => setArticle(null))
      .finally(() => setLoading(false));
  }, [slug, projectId]);

  return { article, loading };
}

export function useCategories(projectId: string | null) {
  const [categories, setCategories] = useState<KbCategory[]>([]);

  useEffect(() => {
    if (!projectId) return;
    api
      .get<KbCategory[]>(`/api/v1/projects/${encodeURIComponent(projectId)}/kb/categories`)
      .then(setCategories)
      .catch(() => setCategories([]));
  }, [projectId]);

  return { categories };
}
