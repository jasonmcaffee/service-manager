'use client'

import { useEffect, useState } from 'react'
import { AlertTriangle, History, SlidersHorizontal, Terminal, X } from 'lucide-react'
import { Service, displayStatus } from '@/types/service'
import { useServicePower } from '@/hooks/useServicePower'
import { PowerButton } from './PowerButton'
import { RevisionHistory } from './RevisionHistory'
import { ServiceFlags } from './ServiceFlags'
import { ServiceSettingsForm } from './ServiceSettingsForm'
import { ServiceTerminal } from './ServiceTerminal'
import { StatusBadge } from './StatusBadge'

interface ServiceModalProps {
  /** The live service row, so the status in the header follows the page's polling. */
  service: Service
  activeProfileId: string | null
  onClose: () => void
  onUpdate: (service: Service) => void
  onPatch: (patch: Partial<Service> & { id: string }) => void
  onDelete: (id: string) => void
}

type Tab = 'terminal' | 'settings' | 'history'

const TABS = [
  { id: 'terminal', label: 'Terminal', Icon: Terminal },
  { id: 'settings', label: 'Settings', Icon: SlidersHorizontal },
  { id: 'history', label: 'Change log', Icon: History },
] as const

/** Closes the modal on Escape, unless the key was pressed inside a text field. */
function useEscapeToClose(onClose: () => void) {
  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      const isTyping = event.target instanceof Element && event.target.matches('input, textarea')
      if (event.key === 'Escape' && !isTyping) onClose()
    }
    window.addEventListener('keydown', handleKeyDown)
    return () => window.removeEventListener('keydown', handleKeyDown)
  }, [onClose])
}

/** The full screen view of one service: power, status, flags, terminal, settings and change log. */
export function ServiceModal({ service, activeProfileId, onClose, onUpdate, onPatch, onDelete }: ServiceModalProps) {
  const [tab, setTab] = useState<Tab>('terminal')
  const [powerError, setPowerError] = useState<string | null>(null)
  // Raised after a revert so the settings form reloads the restored configuration. A profile
  // switch reloads it too, because three of its fields belong to the active profile.
  const [settingsVersion, setSettingsVersion] = useState(0)
  const { isBusy, togglePower } = useServicePower(service, onPatch, setPowerError)
  const status = displayStatus(service)
  useEscapeToClose(onClose)

  /** Reads the service again after a revert and hands it to the page and the settings form. */
  const reloadAfterRevert = async () => {
    const res = await fetch(`/api/services/${service.id}`).catch(() => null)
    if (!res?.ok) return
    onUpdate(await res.json())
    setSettingsVersion(version => version + 1)
  }

  return (
    <div role="dialog" aria-modal="true" aria-label={service.name} className="service-modal fixed inset-0 z-50 flex flex-col bg-surface-200 animate-fade-in">
      <header className="flex-shrink-0 px-4 py-3 flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-zinc-800">
        <PowerButton serviceName={service.name} status={status} isBusy={isBusy} onToggle={() => { setPowerError(null); togglePower() }} />
        <div className="flex-1 min-w-[200px]">
          <h2 className="text-lg font-semibold text-zinc-100 truncate">{service.name}</h2>
          {service.description && <p className="text-xs text-zinc-500 truncate" title={service.description}>{service.description}</p>}
        </div>
        <StatusBadge status={status} pid={service.pid ?? undefined} />
        {service.port != null && <span className="text-xs text-zinc-400">Port {service.port}</span>}
        {service.port == null && !service.noPort && (
          <span className="flex items-center gap-1 text-xs text-yellow-400" title="Without a port the service is not adopted after a Service Manager restart. Set one in Settings.">
            <AlertTriangle size={12} /> No port set
          </span>
        )}
        <ServiceFlags service={service} onUpdate={onUpdate} />
        <button type="button" onClick={onClose} className="btn-ghost p-2" aria-label="Close" title="Close (Esc)">
          <X size={20} />
        </button>
      </header>

      {powerError && <p role="alert" className="flex-shrink-0 px-4 py-2 text-sm text-red-400 bg-red-500/10 border-b border-red-500/30">{powerError}</p>}

      <div role="tablist" className="flex-shrink-0 px-4 flex items-center gap-1 border-b border-zinc-800">
        {TABS.map(({ id, label, Icon }) => (
          <button
            key={id}
            type="button"
            role="tab"
            aria-selected={tab === id}
            onClick={() => setTab(id)}
            className={`flex items-center gap-1.5 px-3 py-2.5 text-sm border-b-2 -mb-px transition-colors ${tab === id ? 'border-accent text-accent' : 'border-transparent text-zinc-500 hover:text-zinc-300'}`}
          >
            <Icon size={14} /> {label}
          </button>
        ))}
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto p-4">
        {tab === 'terminal' && <ServiceTerminal serviceId={service.id} isStarting={status === 'starting'} />}
        {/* Stays mounted while hidden so unsaved edits survive a look at the terminal. */}
        <div className={tab === 'settings' ? '' : 'hidden'}>
          <ServiceSettingsForm
            key={`${activeProfileId}-${settingsVersion}`}
            service={service}
            activeProfileId={activeProfileId}
            onClose={onClose}
            onSave={onUpdate}
            onDelete={onDelete}
            onShowHistory={() => setTab('history')}
          />
        </div>
        {tab === 'history' && <RevisionHistory serviceId={service.id} onReverted={reloadAfterRevert} />}
      </div>
    </div>
  )
}
