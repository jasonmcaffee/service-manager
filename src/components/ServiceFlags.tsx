'use client'

import { useState } from 'react'
import { Service } from '@/types/service'
import { ReasonPrompt } from './ReasonPrompt'

type FlagField = 'wsl' | 'noPort' | 'startOnBoot' | 'autoRestart'

interface ServiceFlagsProps {
  service: Service
  onUpdate: (service: Service) => void
}

interface FlagDefinition {
  field: FlagField
  label: string
  promptLabel: string
  onStyle: string
  onTitle: string
  offTitle: string
}

const FLAGS: FlagDefinition[] = [
  { field: 'wsl', label: 'WSL', promptLabel: 'WSL mode', onStyle: 'bg-purple-500/20 text-purple-400 border-purple-500/30', onTitle: 'WSL service: health checked via WSL port map only', offTitle: 'Enable for services running inside WSL' },
  { field: 'noPort', label: 'No-port', promptLabel: 'No-port mode', onStyle: 'bg-blue-500/20 text-blue-400 border-blue-500/30', onTitle: 'No-port mode: service runs without a port', offTitle: 'Enable no-port mode for services with no HTTP port' },
  { field: 'startOnBoot', label: 'Auto-start', promptLabel: 'Start on boot', onStyle: 'bg-accent/20 text-accent border-accent/30', onTitle: 'Starts on boot', offTitle: 'Does not start on boot' },
  { field: 'autoRestart', label: 'Auto-restart', promptLabel: 'Auto-restart', onStyle: 'bg-emerald-500/20 text-emerald-400 border-emerald-500/30', onTitle: 'Comes back on its own if it dies. A deliberate Stop still keeps it stopped.', offTitle: 'Stays down if it dies. Nothing will restart it.' },
]

const OFF_STYLE = 'bg-zinc-800/50 text-zinc-500 border-zinc-700/50 hover:border-zinc-600'

/**
 * The four one click flags of a service. Each flip is a configuration change, so it asks
 * for a reason and is recorded in the change log like an edit in the settings form.
 */
export function ServiceFlags({ service, onUpdate }: ServiceFlagsProps) {
  const [pending, setPending] = useState<FlagDefinition | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [isSaving, setIsSaving] = useState(false)
  const next = pending ? !service[pending.field] : false

  /**
   * Sends the pending flag with the reason the user gave.
   * @param reason - why this flag is being flipped
   */
  const confirmFlag = async (reason: string) => {
    if (!pending) return
    setIsSaving(true)
    setError(null)
    try {
      const res = await fetch(`/api/services/${service.id}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ [pending.field]: next, reason }),
      })
      const data = await res.json().catch(() => null)
      if (!res.ok) throw new Error(data?.error ?? 'Failed to update service')
      onUpdate(data)
      setPending(null)
    } catch (err: any) {
      console.error('Failed to update service:', err)
      setError(err?.message ?? 'Failed to update service')
    } finally {
      setIsSaving(false)
    }
  }

  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {FLAGS.map(flag => (
        <button
          key={flag.field}
          type="button"
          onClick={() => { setError(null); setPending(flag) }}
          className={`px-2 py-1 rounded border text-xs font-medium transition-colors ${service[flag.field] ? flag.onStyle : OFF_STYLE}`}
          title={service[flag.field] ? flag.onTitle : flag.offTitle}
          aria-pressed={service[flag.field]}
        >
          {flag.label}
        </button>
      ))}
      <ReasonPrompt
        isOpen={pending !== null}
        title={`${next ? 'Enable' : 'Disable'} ${pending?.promptLabel ?? ''}`}
        summary={`Changing "${service.name}": ${pending?.promptLabel} ${next ? 'on' : 'off'}.`}
        confirmLabel="Apply change"
        error={error}
        isBusy={isSaving}
        onCancel={() => setPending(null)}
        onConfirm={confirmFlag}
      />
    </div>
  )
}
