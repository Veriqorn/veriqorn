import { describe, expect, test } from 'vitest'

import { validateLoginSearch } from '@/router/search'

describe('login redirect target', () => {
  test('keeps a path of this application with its query', () => {
    expect(validateLoginSearch({ redirectTo: '/launches?page=2' }).redirectTo).toBe('/launches?page=2')
  })

  test.each(['https://evil.example', '//evil.example', '/\\evil.example', '/\t/evil.example', 'javascript:alert(1)'])(
    'drops %j, which leads elsewhere',
    (redirectTo) => {
      expect(validateLoginSearch({ redirectTo }).redirectTo).toBeUndefined()
    },
  )
})
