const STORAGE_KEY = "veriqorn.kb.projectId";
const DEFAULT_PROJECT_ID = "default";

const normalizeProjectId = (value: string | null): string | null => {
  if (!value) {
    return null;
  }

  return value.trim() || null;
};

export function resolveKbProjectId(): string {
  if (typeof window === "undefined") {
    return DEFAULT_PROJECT_ID;
  }

  const fromSearch = normalizeProjectId(
    new URLSearchParams(window.location.search).get("projectId"),
  );
  if (fromSearch !== null) {
    window.localStorage.setItem(STORAGE_KEY, String(fromSearch));
    return fromSearch;
  }

  const fromStorage = normalizeProjectId(
    window.localStorage.getItem(STORAGE_KEY),
  );
  return fromStorage ?? DEFAULT_PROJECT_ID;
}
