// Addresses of the installation. The container writes them to
// /runtime-config.js when it starts, so one build serves every installation.
declare global {
  interface Window {
    __VERIQORN_KB_CONFIG__?: { apiUrl?: string; platformUrl?: string };
  }
}

const config = window.__VERIQORN_KB_CONFIG__ ?? {};

export const env = {
  apiUrl: config.apiUrl || import.meta.env.VITE_API_URL || "http://localhost:3001",
  platformUrl:
    config.platformUrl || import.meta.env.VITE_PLATFORM_URL || "http://localhost:3000",
};
