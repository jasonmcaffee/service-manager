'use client'

import { Service, displayStatus } from '@/types/service'
import { useServicePower } from '@/hooks/useServicePower'
import { PowerButton } from './PowerButton'

interface ServiceCardProps {
  service: Service
  onPatch: (patch: Partial<Service> & { id: string }) => void
  onOpen: (id: string) => void
  onError: (message: string) => void
}

/**
 * One service in the grid: an on and off button and the service name.
 * Clicking the name area opens the service modal, which holds everything else.
 */
export function ServiceCard({ service, onPatch, onOpen, onError }: ServiceCardProps) {
  const { isBusy, togglePower } = useServicePower(service, onPatch, onError)
  const status = displayStatus(service)

  return (
    <div className="card service-card flex items-stretch hover:border-zinc-600 transition-colors" data-status={status}>
      <div className="p-2 pr-0 flex items-center">
        <PowerButton serviceName={service.name} status={status} isBusy={isBusy} onToggle={togglePower} />
      </div>
      <button
        type="button"
        onClick={() => onOpen(service.id)}
        className="flex-1 min-w-0 px-3 text-left"
        title={service.description ? `${service.name}\n${service.description}` : service.name}
      >
        <h3 className={`font-medium text-sm leading-tight line-clamp-2 ${status === 'stopped' ? 'text-zinc-400' : 'text-zinc-100'}`}>{service.name}</h3>
      </button>
    </div>
  )
}
