import { describe, expect, it } from "bun:test";

import { ProjectsService } from "../src/domain/projects";
import type { Project } from "../src/entities/project.entity";

const projectRow = (): Project => ({
  id: "synthetic-project",
  name: "Synthetic project",
  key: "synthetic-project",
  description: null,
  isDefault: false,
  isArchived: false,
  createdAt: new Date("2026-12-18T10:00:00.000Z"),
  updatedAt: new Date("2026-12-18T10:00:00.000Z"),
} as Project);

const serviceFor = (project: Project): ProjectsService => {
  const repository = {
    findOne: async ({ where }: { where: { id: string } }) => where.id === project.id ? project : null,
    save: async (value: Project) => Object.assign(project, value),
  };
  return new ProjectsService(repository as never, {} as never);
};

describe("project lifecycle", () => {
  it("returns the archived project after the soft-archive write", async () => {
    const project = projectRow();

    const archived = await serviceFor(project).archiveProject(project.id);

    expect(archived).toMatchObject({ id: project.id, isArchived: true, isDefault: false });
  });

  it("returns the archived project when PATCH updates archive state", async () => {
    const project = projectRow();

    const updated = await serviceFor(project).updateProject(project.id, { isArchived: true });

    expect(updated).toMatchObject({ id: project.id, isArchived: true, isDefault: false });
  });
});
