import { ArrowLeft, BookOpen, Sparkles } from "lucide-react";
import { useEffect, useState } from "react";
import { useAuth } from "@/hooks/use-auth";
import { api } from "@/lib/api-client";
import { env } from "@/lib/env";

type ProjectOption = { id: string; name: string; isArchived?: boolean };

export function KbHeader({ projectId }: { projectId: string | null }) {
  const { user } = useAuth();
  const [projects, setProjects] = useState<ProjectOption[]>([]);

  useEffect(() => {
    api.get<ProjectOption[]>("/api/v1/projects")
      .then((items) => setProjects(items.filter((project) => !project.isArchived)))
      .catch(() => setProjects([]));
  }, []);

  // A member of some projects only may not have the one of the address.
  useEffect(() => {
    if (projects.length > 0 && !projects.some((project) => project.id === projectId)) {
      changeProject(projects[0].id);
    }
  }, [projects, projectId]);

  const changeProject = (nextProjectId: string) => {
    const url = new URL(window.location.href);
    url.searchParams.set("projectId", nextProjectId);
    window.localStorage.setItem("veriqorn.kb.projectId", nextProjectId);
    window.location.assign(url.toString());
  };

  return (
    <header className="kb-header">
      <div className="kb-header__bar">
        <div className="kb-header__brand">
          <div className="kb-header__glyph">
            <BookOpen size={18} />
          </div>
          <div>
            <p className="kb-header__eyebrow">Veriqorn</p>
            <span className="kb-header__title">Knowledge Base</span>
          </div>
        </div>

        {user ? (
          <div className="kb-header__meta">
            <div className="kb-header__pill">
              <Sparkles size={14} />
              <span>Business view</span>
            </div>
            {projectId ? (
              <label className="kb-header__project">
                <span>Project</span>
                <select aria-label="Knowledge Base project" onChange={(event) => changeProject(event.target.value)} value={projectId}>
                  {projects.length === 0 ? <option value={projectId}>{projectId}</option> : null}
                  {projects.map((project) => <option key={project.id} value={project.id}>{project.name}</option>)}
                </select>
              </label>
            ) : null}
            <a className="kb-header__back" href={env.platformUrl}>
              <ArrowLeft size={14} />
              Back to platform
            </a>
          </div>
        ) : null}
      </div>
    </header>
  );
}
