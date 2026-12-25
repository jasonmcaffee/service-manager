import { useCallback, useEffect, useState } from 'react'

/**
 * Polls one service's terminal output and Service Manager events once a second.
 * Only the open service modal uses it, so the grid no longer polls output for every service.
 * @param serviceId - the service whose output is shown
 */
export function useServiceOutput(serviceId: string): { output: string[]; events: string[]; clearOutput: () => Promise<void> } {
  const [output, setOutput] = useState<string[]>([])
  // Service Manager events outlive the run log: why the last run ended, refused starts,
  // profile switch stops and automatic restart attempts (task-1593).
  const [events, setEvents] = useState<string[]>([])

  const fetchOutput = useCallback(async () => {
    try {
      const res = await fetch(`/api/services/${serviceId}/output`)
      if (!res.ok) return
      const data = await res.json()
      setOutput(data.output || [])
      setEvents(data.events || [])
    } catch (error) {
      console.error('Failed to fetch output:', error)
    }
  }, [serviceId])

  useEffect(() => {
    fetchOutput()
    const interval = setInterval(fetchOutput, 1000)
    return () => clearInterval(interval)
  }, [fetchOutput])

  const clearOutput = useCallback(async () => {
    try {
      await fetch(`/api/services/${serviceId}/output`, { method: 'DELETE' })
      setOutput([])
    } catch (error) {
      console.error('Failed to clear output:', error)
    }
  }, [serviceId])

  return { output, events, clearOutput }
}
