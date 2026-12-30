import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react'
import { ApiError, api, type Space } from './api'

const SPACE_KEY = 'cue_store_space'
export const GLOBAL_SPACE = 'global'

type SpaceContextValue = {
  spaces: Space[]
  selected: string
  selectedSpace: Space | null
  /** Pass to read endpoints; undefined means Global (all spaces). */
  spaceParam: string | undefined
  /** Pass to write requests; undefined means the backend writes to Default. */
  writeSpaceId: string | undefined
  loading: boolean
  loadError: string
  selectSpace: (id: string) => void
  refresh: () => Promise<void>
  createSpace: (input: { name: string; description?: string }) => Promise<Space>
  updateSpace: (id: string, input: { name?: string; description?: string }) => Promise<Space>
  deleteSpace: (id: string) => Promise<void>
}

const SpaceContext = createContext<SpaceContextValue | null>(null)

function storedSelection(): string {
  try {
    const value = localStorage.getItem(SPACE_KEY)
    return value && value.trim() ? value : GLOBAL_SPACE
  } catch {
    return GLOBAL_SPACE
  }
}

function errorMessage(e: unknown, fallback: string): string {
  if (e instanceof ApiError) return e.message
  if (e instanceof Error && e.message) return e.message
  return fallback
}

export function SpaceProvider({ children }: { children: ReactNode }) {
  const [spaces, setSpaces] = useState<Space[]>([])
  const [selected, setSelected] = useState<string>(storedSelection)
  const [loading, setLoading] = useState(true)
  const [loadError, setLoadError] = useState('')

  const refresh = useCallback(async () => {
    try {
      const res = await api.spaces()
      setSpaces(res.spaces)
      setLoadError('')
    } catch (e) {
      setLoadError(errorMessage(e, 'Could not load spaces'))
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => {
    void refresh()
  }, [refresh])

  // Drop stale selections (deleted space, different user, cleared storage).
  useEffect(() => {
    if (loading) return
    if (selected !== GLOBAL_SPACE && !spaces.some((s) => s.id === selected)) {
      setSelected(GLOBAL_SPACE)
    }
  }, [loading, spaces, selected])

  useEffect(() => {
    try {
      localStorage.setItem(SPACE_KEY, selected)
    } catch {
      // Selection still applies for this tab if storage is unavailable.
    }
  }, [selected])

  const selectSpace = useCallback((id: string) => {
    setSelected(id || GLOBAL_SPACE)
  }, [])

  const createSpace = useCallback(
    async (input: { name: string; description?: string }) => {
      const res = await api.createSpace(input)
      setSpaces((prev) =>
        [...prev.filter((s) => s.id !== res.space.id), res.space].sort((a, b) => {
          if (a.is_default !== b.is_default) return a.is_default ? -1 : 1
          return new Date(a.created_at).getTime() - new Date(b.created_at).getTime()
        }),
      )
      setSelected(res.space.id)
      return res.space
    },
    [],
  )

  const updateSpace = useCallback(
    async (id: string, input: { name?: string; description?: string }) => {
      const res = await api.updateSpace(id, input)
      setSpaces((prev) => prev.map((s) => (s.id === id ? res.space : s)))
      return res.space
    },
    [],
  )

  const deleteSpace = useCallback(
    async (id: string) => {
      await api.deleteSpace(id)
      setSpaces((prev) => prev.filter((s) => s.id !== id))
      setSelected((prev) => (prev === id ? GLOBAL_SPACE : prev))
    },
    [],
  )

  const effectiveSelected = useMemo(() => {
    if (selected === GLOBAL_SPACE) return GLOBAL_SPACE
    return spaces.some((s) => s.id === selected) ? selected : GLOBAL_SPACE
  }, [selected, spaces])

  const selectedSpace = useMemo(
    () => spaces.find((s) => s.id === effectiveSelected) ?? null,
    [spaces, effectiveSelected],
  )

  const value = useMemo<SpaceContextValue>(
    () => ({
      spaces,
      selected: effectiveSelected,
      selectedSpace,
      spaceParam: selectedSpace ? selectedSpace.id : undefined,
      writeSpaceId: selectedSpace ? selectedSpace.id : undefined,
      loading,
      loadError,
      selectSpace,
      refresh,
      createSpace,
      updateSpace,
      deleteSpace,
    }),
    [
      spaces,
      effectiveSelected,
      selectedSpace,
      loading,
      loadError,
      selectSpace,
      refresh,
      createSpace,
      updateSpace,
      deleteSpace,
    ],
  )

  if (loading) return <div className="loading">Loading</div>

  return <SpaceContext.Provider value={value}>{children}</SpaceContext.Provider>
}

export function useSpaces(): SpaceContextValue {
  const ctx = useContext(SpaceContext)
  if (!ctx) throw new Error('useSpaces must be used inside SpaceProvider')
  return ctx
}
