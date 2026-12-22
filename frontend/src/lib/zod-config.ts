import { config } from 'zod'

// zod compiles schemas with eval when it can, and asks for it to find out. The
// Content Security Policy forbids eval, so that question only reports a violation.
// Import this before any module that defines a schema.
config({ jitless: true })
