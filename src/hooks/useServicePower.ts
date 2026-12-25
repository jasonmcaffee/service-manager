import { useCallback, useState } from 'react'
import { Service } from '@/types/service'

/**
 * Starts or stops one service and reports a refusal to the caller.
 * @param service - the service the power button belongs to
 * @param onPatch - applies the new status to this service without a full refetch
 * @param onError - receives the reason when the Service Manager refuses the action
 */
export function useServicePower(service: Service, onPatch: (patch: Partial<Service> & { id: string }) => void, onError: (message: string) => void): { isBusy: boolean; togglePower: () => Promise<void> } {
  const [isBusy, setIsBusy] = useState(false)
  const action = service.status === 'running' ? 'stop' : 'start'

  const togglePower = useCallback(async () => {
    setIsBusy(true)
    try {
      const res = await fetch(`/api/services/${service.id}/control`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ action }),
      })
      const result = await res.json().catch(() => null)
      if (!res.ok) throw new Error(result?.error ?? `The Service Manager answered ${res.status}`)
      onPatch({ id: service.id, status: result.status, pid: result.pid ?? null })
    } catch (error: any) {
      console.error(`Failed to ${action} service:`, error)
      onError(`Could not ${action} ${service.name}: ${error?.message ?? 'unknown error'}`)
    } finally {
      setIsBusy(false)
    }
  }, [service.id, service.name, action, onPatch, onError])

  return { isBusy, togglePower }
}
