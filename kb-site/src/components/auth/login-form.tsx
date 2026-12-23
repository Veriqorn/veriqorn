import { useEffect, useState } from "react";
import { BookOpen, LockKeyhole, Orbit, Sparkles } from "lucide-react";
import { useAuth } from "@/hooks/use-auth";

export function LoginForm() {
  const { login, loading, user } = useAuth();
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!loading && user) {
      window.location.href = "/";
    }
  }, [loading, user]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError("");
    setSubmitting(true);

    try {
      await login(email, password);
      window.location.href = "/";
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : "Login failed");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    loading ? (
      <div className="kb-loading-shell">
        <div className="kb-loading-card">
          <div className="kb-loading-orb" />
          <p>Restoring your knowledge workspace...</p>
        </div>
      </div>
    ) : (
    <div className="kb-login">
      <div className="kb-login__backdrop" />
      <div className="kb-login__grid">
        <section className="kb-login__hero">
          <div className="kb-login__badge">
            <Sparkles size={14} />
            Separate stakeholder workspace
          </div>
          <h1 className="kb-login__title">
            Documentation and AI answers in a dedicated knowledge portal.
          </h1>
          <p className="kb-login__copy">
            This site is intentionally separate from the test-results platform.
            Product, support, and delivery teams can jump straight into the
            business-facing knowledge layer without navigating execution data.
          </p>
          <div className="kb-login__highlights">
            <div className="kb-login__highlight">
              <Orbit size={18} />
              <span>Standalone login and cleaner reading flow</span>
            </div>
            <div className="kb-login__highlight">
              <BookOpen size={18} />
              <span>Generated articles organized for non-technical readers</span>
            </div>
            <div className="kb-login__highlight">
              <LockKeyhole size={18} />
              <span>AI answers from the articles of your project</span>
            </div>
          </div>
        </section>

        <div className="kb-login__card">
          <div className="kb-login__brand">
            <div className="kb-login__brand-icon">
              <BookOpen size={28} />
            </div>
            <div>
              <p className="kb-login__brand-eyebrow">Veriqorn</p>
              <h2 className="kb-login__brand-title">Knowledge Base</h2>
            </div>
          </div>

          <div className="kb-login__intro">
            <p className="kb-login__intro-title">Sign in</p>
            <p className="kb-login__intro-copy">
              Use your workspace credentials to enter the documentation portal.
            </p>
          </div>

          <form onSubmit={handleSubmit} className="kb-login__form">
            {error ? <div className="kb-login__error">{error}</div> : null}

            <div className="kb-login__field">
              <label className="kb-login__label">Email</label>
              <input
                type="email"
                value={email}
                onChange={(e) => setEmail(e.target.value)}
                required
                className="kb-login__input"
                placeholder="you@company.com"
              />
            </div>

            <div className="kb-login__field">
              <label className="kb-login__label">Password</label>
              <input
                type="password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                required
                className="kb-login__input"
                placeholder="Enter your password"
              />
            </div>

            <button
              type="submit"
              disabled={submitting}
              className="kb-login__submit"
            >
              {submitting ? "Signing in..." : "Enter Knowledge Base"}
            </button>
          </form>
        </div>
      </div>
    </div>
    )
  );
}
