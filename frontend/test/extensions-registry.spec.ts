import { describe, expect, test } from 'vitest'

import { navigationContributions, parseFrontendExtensionManifest, resultDetailContributions, routeContributions, settingsContributions } from '@/extensions/registry'

describe('frontend extension registry', () => {
  test('orders result-detail contributions without exposing extension internals', () => {
    const component = () => null
    const contributions = resultDetailContributions([{
      manifest: { id: 'example', requiresCore: '*', sdkApiVersion: 1, version: '1.0.0' },
      moduleUrl: 'http://localhost/extensions/example.js',
      resultDetails: [
        { component, id: 'later', label: 'Later', order: 20 },
        { component, id: 'first', label: 'First', order: 10 },
      ],
    }])
    expect(contributions.map((item) => item.id)).toEqual(['first', 'later'])
  })

  test('accepts a same-origin extension manifest and orders contributions', () => {
    expect(parseFrontendExtensionManifest({
      schemaVersion: 1,
      extensions: [{ id: 'ai-example', version: '1.0.0', module: '/extensions/ai-example.js', sdkApiVersion: 1, requiresCore: '*' }],
    })).toMatchObject({ extensions: [{ id: 'ai-example' }] })

    const extensions = [{
      moduleUrl: 'http://localhost/extensions/ai-example.js',
      manifest: { id: 'ai-example', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' },
      navigation: [
        { id: 'ai', label: 'AI', href: '/extensions/ai-example/ai', order: 20 },
        { id: 'kb', label: 'Knowledge Base', href: '/extensions/ai-example/kb', order: 10 },
      ],
      routes: [{ id: 'ai', path: '/extensions/ai-example/ai', component: () => null }],
      settings: [{ id: 'ai-settings', title: 'AI settings', order: 5, component: () => null }],
    }]

    expect(navigationContributions(extensions)).toMatchObject([{ id: 'kb' }, { id: 'ai' }])
    expect(routeContributions(extensions)).toMatchObject([{ id: 'ai' }])
    expect(settingsContributions(extensions)).toMatchObject([{ id: 'ai-settings' }])
  })

  test('rejects a manifest that would load a remote module', () => {
    expect(() => parseFrontendExtensionManifest({
      schemaVersion: 1,
      extensions: [{ id: 'remote', version: '1.0.0', module: 'https://example.com/extension.js', sdkApiVersion: 1, requiresCore: '*' }],
    })).toThrow('Invalid frontend extension manifest entry')
  })

  test('rejects a navigation contribution outside the extension namespace', () => {
    expect(() => navigationContributions([{
      moduleUrl: 'http://localhost/extensions/example.js',
      manifest: { id: 'example', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' },
      navigation: [{ id: 'core-takeover', label: 'Takeover', href: '/settings' }],
    }])).toThrow('navigation must use the /extensions/ namespace')
  })

  test('rejects a route contribution outside the extension namespace', () => {
    expect(() => routeContributions([{
      moduleUrl: 'http://localhost/extensions/example.js',
      manifest: { id: 'example', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' },
      routes: [{ id: 'core-takeover', path: '/settings', component: () => null }],
    }])).toThrow('route path must use the /extensions/ namespace')
  })
})
