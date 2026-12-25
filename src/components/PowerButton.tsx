'use client'

import { Power } from 'lucide-react'
import { ServiceStatus } from '@/types/service'

interface PowerButtonProps {
  serviceName: string
  status: ServiceStatus
  isBusy: boolean
  onToggle: () => void
}

const STATUS_STYLES: Record<ServiceStatus, string> = {
  running: 'bg-green-500/20 text-green-400 border-green-500/50 hover:bg-green-500/30',
  starting: 'bg-amber-500/20 text-amber-400 border-amber-500/50',
  error: 'bg-red-500/20 text-red-400 border-red-500/50 hover:bg-red-500/30',
  stopped: 'bg-zinc-800/60 text-zinc-500 border-zinc-700/60 hover:text-zinc-300',
}

/**
 * The on and off button for one service. Its color is the status indicator:
 * green running, amber starting, red error, gray stopped.
 */
export function PowerButton({ serviceName, status, isBusy, onToggle }: PowerButtonProps) {
  const isRunning = status === 'running'
  const isWaiting = isBusy || status === 'starting'
  return (
    <button
      type="button"
      onClick={onToggle}
      disabled={isWaiting}
      className={`w-9 h-9 rounded-lg border flex items-center justify-center flex-shrink-0 transition-colors ${STATUS_STYLES[status]} ${isWaiting ? 'opacity-60 cursor-wait' : ''}`}
      title={isRunning ? 'Stop service' : 'Start service'}
      aria-label={`${isRunning ? 'Stop' : 'Start'} ${serviceName}`}
      aria-pressed={isRunning}
    >
      <Power size={16} className={isWaiting ? 'animate-pulse' : ''} />
    </button>
  )
}
