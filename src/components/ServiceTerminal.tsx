'use client'

import { useState } from 'react'
import { useServiceOutput } from '@/hooks/useServiceOutput'
import { TerminalOutput } from './TerminalOutput'

interface ServiceTerminalProps {
  serviceId: string
  isStarting: boolean
}

/**
 * The Terminal tab: the service's own output, with the Service Manager's events above it.
 * The events are separate because every start truncates the run log, which would otherwise
 * erase the note explaining why the previous run ended.
 */
export function ServiceTerminal({ serviceId, isStarting }: ServiceTerminalProps) {
  const { output, events, clearOutput } = useServiceOutput(serviceId)
  const [isEventsOpen, setIsEventsOpen] = useState(false)

  return (
    <div className="h-full flex flex-col gap-3">
      {events.length > 0 && (
        <div className="flex-shrink-0">
          <button type="button" onClick={() => setIsEventsOpen(open => !open)} aria-expanded={isEventsOpen} className="text-xs text-zinc-500 hover:text-zinc-300 transition-colors">
            {isEventsOpen ? '▾' : '▸'} Service Manager events ({events.length})
          </button>
          {isEventsOpen && (
            <div className="mt-1 max-h-48 overflow-y-auto rounded bg-zinc-900/60 border border-zinc-800 p-2 space-y-0.5">
              {events.map((line, i) => (
                <div key={i} className="text-xs font-mono text-zinc-400 break-words">{line}</div>
              ))}
            </div>
          )}
        </div>
      )}
      <div className="flex-1 min-h-0">
        <TerminalOutput output={output} onClear={clearOutput} isLoading={isStarting} />
      </div>
    </div>
  )
}
