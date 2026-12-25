'use client'

import { useState, useEffect, useCallback, memo } from 'react'
import {
  DndContext,
  closestCenter,
  PointerSensor,
  useSensor,
  useSensors,
  DragEndEvent,
} from '@dnd-kit/core'
import {
  SortableContext,
  useSortable,
  rectSortingStrategy,
  arrayMove,
} from '@dnd-kit/sortable'
import { CSS } from '@dnd-kit/utilities'
import { Service, RunProfile } from '@/types/service'
import { ServiceCard } from '@/components/ServiceCard'
import { AddServiceModal } from '@/components/AddServiceModal'
import { ServiceModal } from '@/components/ServiceModal'
import { Header } from '@/components/Header'
import { useServiceOrder } from '@/hooks/useServiceOrder'
import { Loader2, ServerOff, X } from 'lucide-react'

interface SortableServiceCardProps {
  service: Service
  onPatch: (patch: Partial<Service> & { id: string }) => void
  onOpen: (id: string) => void
  onError: (message: string) => void
}

interface ProfileSwitchStatus {
  applying: boolean
  switch: {
    profileName: string
    completed: number
    total: number
    current: string | null
  } | null
}

/** Wraps ServiceCard so it can be dragged to a new place. Memoized to prevent sibling re-renders. */
const SortableServiceCard = memo(function SortableServiceCard({ service, onPatch, onOpen, onError }: SortableServiceCardProps) {
  const { listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id: service.id })

  const style = {
    transform: CSS.Transform.toString(transform),
    transition,
    opacity: isDragging ? 0.5 : 1,
  }

  return (
    <div ref={setNodeRef} style={style} {...listeners}>
      <ServiceCard service={service} onPatch={onPatch} onOpen={onOpen} onError={onError} />
    </div>
  )
}, (prev, next) => {
  // Only re-render when something the card shows changes. The callbacks are stable.
  return (
    prev.service.id === next.service.id &&
    prev.service.status === next.service.status &&
    prev.service.noPort === next.service.noPort &&
    prev.service.name === next.service.name &&
    prev.service.description === next.service.description
  )
})

export default function Home() {
  const [services, setServices] = useState<Service[]>([])
  const [profiles, setProfiles] = useState<RunProfile[]>([])
  const [activeProfile, setActiveProfile] = useState<RunProfile | null>(null)
  const [isLoading, setIsLoading] = useState(true)
  const [isAddModalOpen, setIsAddModalOpen] = useState(false)
  const [openServiceId, setOpenServiceId] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [profileSwitchStatus, setProfileSwitchStatus] = useState<ProfileSwitchStatus>({ applying: false, switch: null })

  const { orderedServices, setOrder } = useServiceOrder(services)

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } })
  )

  const fetchServices = useCallback(async () => {
    try {
      const res = await fetch('/api/services')
      if (res.ok) {
        const data = await res.json()
        setServices(data)
        setError(null)
      } else {
        throw new Error('Failed to fetch services')
      }
    } catch (error: any) {
      setError(error.message)
    } finally {
      setIsLoading(false)
    }
  }, [])

  const fetchProfiles = useCallback(async () => {
    try {
      const res = await fetch('/api/profiles')
      if (res.ok) {
        const data: RunProfile[] = await res.json()
        setProfiles(data)
        setActiveProfile(data.find(p => p.isActive) ?? null)
      }
    } catch {
      // profiles are non-critical for initial render
    }
  }, [])

  /** Refreshes the background profile application progress shown in the header. */
  const fetchProfileSwitchStatus = useCallback(async () => {
    try {
      const res = await fetch('/api/profiles/switch-status')
      if (res.ok) setProfileSwitchStatus(await res.json())
    } catch {
      // The service list remains usable if the optional progress endpoint is unavailable.
    }
  }, [])

  useEffect(() => {
    const triggerStartup = async () => {
      try {
        await fetch('/api/services/startup', { method: 'POST' })
      } catch (error) {
        console.error('Failed to trigger startup services:', error)
      }
    }
    triggerStartup()
  }, [])

  useEffect(() => {
    fetchServices()
    fetchProfiles()
    fetchProfileSwitchStatus()
    const interval = setInterval(() => {
      fetchServices()
      fetchProfiles()
      fetchProfileSwitchStatus()
    }, 2000)
    return () => clearInterval(interval)
  }, [fetchServices, fetchProfiles, fetchProfileSwitchStatus])

  const handleDragEnd = (event: DragEndEvent) => {
    const { active, over } = event
    if (!over || active.id === over.id) return
    const oldIndex = orderedServices.findIndex(s => s.id === active.id)
    const newIndex = orderedServices.findIndex(s => s.id === over.id)
    const reordered = arrayMove(orderedServices, oldIndex, newIndex)
    setOrder(reordered.map(s => s.id))
  }

  const handleSwitchProfile = async (profileId: string) => {
    if (profileSwitchStatus.applying) return
    try {
      setProfileSwitchStatus({ applying: true, switch: null })
      const res = await fetch('/api/profiles/active', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ profileId }),
      })
      if (res.ok) {
        const result = await res.json()
        setActiveProfile(result.profile)
        setProfiles(current => current.map(profile => ({ ...profile, isActive: profile.id === result.profile.id })))
        setProfileSwitchStatus({ applying: result.applying, switch: result.switch })
        await Promise.all([fetchProfiles(), fetchServices(), fetchProfileSwitchStatus()])
      } else {
        const result = await res.json()
        throw new Error(result.error || 'Failed to switch profile')
      }
    } catch (error) {
      console.error('Failed to switch profile:', error)
      setError(error instanceof Error ? error.message : 'Failed to switch profile')
      await fetchProfileSwitchStatus()
    }
  }

  const handleRenameProfile = async (profileId: string, name: string) => {
    try {
      const res = await fetch(`/api/profiles/${profileId}`, {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name }),
      })
      if (res.ok) await fetchProfiles()
    } catch (error) {
      console.error('Failed to rename profile:', error)
    }
  }

  const handleCreateProfile = async () => {
    const name = prompt('New profile name:')
    if (!name?.trim()) return
    try {
      const res = await fetch('/api/profiles', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: name.trim() }),
      })
      if (res.ok) await fetchProfiles()
    } catch (error) {
      console.error('Failed to create profile:', error)
    }
  }

  // These three handlers must use functional setState so they don't close over a
  // stale `services` snapshot. Memoized SortableServiceCard caches its props,
  // including the version of `handleUpdateService` from its last render; without
  // useCallback + functional updater, firing onUpdate could overwrite the array
  // with stale data and visually revert every sibling card for one paint cycle.
  const handleAddService = useCallback((service: Service) => {
    setServices(prev => [...prev, service])
  }, [])

  const handleUpdateService = useCallback((updated: Service) => {
    setServices(prev => prev.map(s => s.id === updated.id ? { ...s, ...updated } : s))
  }, [])

  /** Applies a partial patch to a single card without refetching all services. */
  const applyServicePatch = useCallback((patch: Partial<Service> & { id: string }) => {
    setServices(prev => prev.map(s => s.id === patch.id ? { ...s, ...patch } : s))
  }, [])

  const handleDeleteService = useCallback((id: string) => {
    setServices(prev => prev.filter(s => s.id !== id))
  }, [])

  const closeService = useCallback(() => setOpenServiceId(null), [])

  const openService = services.find(s => s.id === openServiceId) ?? null
  const runningCount = services.filter(s => s.status === 'running').length

  return (
    <div className="min-h-screen">
      <Header
        onAddService={() => setIsAddModalOpen(true)}
        runningCount={runningCount}
        totalCount={services.length}
        profiles={profiles}
        activeProfile={activeProfile}
        isSwitchingProfile={profileSwitchStatus.applying}
        switchProgress={profileSwitchStatus.applying && profileSwitchStatus.switch
          ? `Applying ${profileSwitchStatus.switch.profileName}: ${profileSwitchStatus.switch.completed}/${profileSwitchStatus.switch.total}${profileSwitchStatus.switch.current ? ` - ${profileSwitchStatus.switch.current}` : ''}`
          : null}
        onSwitchProfile={handleSwitchProfile}
        onCreateProfile={handleCreateProfile}
        onRenameProfile={handleRenameProfile}
      />

      <main className="w-full px-4 py-4">
        {actionError && (
          <div role="alert" className="mb-3 flex items-start gap-3 text-sm text-red-400 bg-red-500/10 border border-red-500/30 rounded-lg px-3 py-2">
            <p className="flex-1 break-words">{actionError}</p>
            <button type="button" onClick={() => setActionError(null)} aria-label="Dismiss" className="p-0.5 hover:text-red-300">
              <X size={16} />
            </button>
          </div>
        )}
        {isLoading ? (
          <div className="flex flex-col items-center justify-center py-20">
            <Loader2 size={40} className="text-accent animate-spin" />
            <p className="mt-4 text-zinc-500">Loading services...</p>
          </div>
        ) : error ? (
          <div className="flex flex-col items-center justify-center py-20">
            <div className="w-16 h-16 rounded-full bg-red-500/10 flex items-center justify-center mb-4">
              <ServerOff size={32} className="text-red-400" />
            </div>
            <p className="text-red-400 mb-2">Failed to load services</p>
            <p className="text-zinc-500 text-sm">{error}</p>
          </div>
        ) : services.length === 0 ? (
          <div className="flex flex-col items-center justify-center py-20">
            <div className="w-20 h-20 rounded-2xl bg-zinc-800/50 flex items-center justify-center mb-6">
              <ServerOff size={40} className="text-zinc-600" />
            </div>
            <h2 className="text-xl font-semibold text-zinc-300 mb-2">No services yet</h2>
            <p className="text-zinc-500 mb-6">Add your first service to get started</p>
            <button onClick={() => setIsAddModalOpen(true)} className="btn-primary">
              Add Your First Service
            </button>
          </div>
        ) : (
          <DndContext
            sensors={sensors}
            collisionDetection={closestCenter}
            onDragEnd={handleDragEnd}
          >
            <SortableContext
              items={orderedServices.map(s => s.id)}
              strategy={rectSortingStrategy}
            >
              <div className="grid grid-cols-[repeat(auto-fill,minmax(210px,1fr))] gap-2">
                {orderedServices.map(service => (
                  <SortableServiceCard
                    key={service.id}
                    service={service}
                    onPatch={applyServicePatch}
                    onOpen={setOpenServiceId}
                    onError={setActionError}
                  />
                ))}
              </div>
            </SortableContext>
          </DndContext>
        )}
      </main>

      <AddServiceModal
        isOpen={isAddModalOpen}
        onClose={() => setIsAddModalOpen(false)}
        onAdd={handleAddService}
      />

      {openService && (
        <ServiceModal
          key={openService.id}
          service={openService}
          activeProfileId={activeProfile?.id ?? null}
          onClose={closeService}
          onUpdate={handleUpdateService}
          onPatch={applyServicePatch}
          onDelete={handleDeleteService}
        />
      )}
    </div>
  )
}
