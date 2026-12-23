import { type ReactNode, useId } from 'react'

import { Checkbox } from '@/components/ui/checkbox'
import { Label } from '@/components/ui/label'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'

export function Field({
  children,
  className = '',
  hint,
  label,
}: {
  children: (id: string) => ReactNode
  className?: string
  hint?: ReactNode
  label: string
}) {
  const id = useId()
  return (
    <div className={`min-w-0 space-y-1.5 ${className}`}>
      <Label htmlFor={id}>{label}</Label>
      {children(id)}
      {hint ? <p className="break-words text-xs text-muted-foreground">{hint}</p> : null}
    </div>
  )
}

export function SelectField<T extends string>({
  disabled,
  hint,
  label,
  onChange,
  options,
  value,
}: {
  disabled?: boolean
  hint?: ReactNode
  label: string
  onChange: (value: T) => void
  options: ReadonlyArray<{ label: string; value: T }>
  value: T
}) {
  return (
    <Field hint={hint} label={label}>
      {(id) => (
        <Select disabled={disabled} onValueChange={(next) => onChange(next as T)} value={value}>
          <SelectTrigger id={id}>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {options.map((option) => (
              <SelectItem key={option.value} value={option.value}>
                {option.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      )}
    </Field>
  )
}

export function CheckboxField({
  checked,
  label,
  onChange,
}: {
  checked: boolean
  label: string
  onChange: (checked: boolean) => void
}) {
  const id = useId()
  return (
    <div className="flex items-center gap-2">
      <Checkbox checked={checked} id={id} onCheckedChange={(next) => onChange(next === true)} />
      <Label htmlFor={id}>{label}</Label>
    </div>
  )
}
