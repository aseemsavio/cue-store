import { useEffect, useRef, useState, type FormEvent } from 'react'
import {
  Check,
  ChevronDown,
  Globe,
  Layers,
  Loader2,
  Lock,
  Pencil,
  Plus,
  Trash2,
  X,
} from 'lucide-react'
import { ApiError, type Space } from './api'
import { GLOBAL_SPACE, useSpaces } from './space'

function message(e: unknown, fallback: string): string {
  if (e instanceof ApiError) return e.message
  if (e instanceof Error && e.message) return e.message
  return fallback
}

export function SpaceSwitcher() {
  const {
    spaces,
    selected,
    selectedSpace,
    loadError,
    selectSpace,
    refresh,
    createSpace,
    updateSpace,
    deleteSpace,
  } = useSpaces()

  const [open, setOpen] = useState(false)
  const [creating, setCreating] = useState(false)
  const [newName, setNewName] = useState('')
  const [newDescription, setNewDescription] = useState('')
  const [editId, setEditId] = useState<string | null>(null)
  const [editName, setEditName] = useState('')
  const [editDescription, setEditDescription] = useState('')
  const [deleteId, setDeleteId] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const wrapRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation()
        closeMenu()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [open])

  const closeMenu = () => {
    setOpen(false)
    setCreating(false)
    setEditId(null)
    setDeleteId(null)
    setError('')
    setNewName('')
    setNewDescription('')
  }

  const openMenu = () => {
    if (open) {
      closeMenu()
      return
    }
    setError('')
    setOpen(true)
  }

  const choose = (id: string) => {
    selectSpace(id)
    closeMenu()
  }

  const submitCreate = async (e: FormEvent) => {
    e.preventDefault()
    const name = newName.trim()
    if (!name || busy) return
    setBusy(true)
    setError('')
    try {
      const description = newDescription.trim()
      await createSpace(description ? { name, description } : { name })
      closeMenu()
    } catch (err) {
      setError(message(err, 'Could not create space'))
    } finally {
      setBusy(false)
    }
  }

  const beginEdit = (space: Space) => {
    setEditId(space.id)
    setEditName(space.name)
    setEditDescription(space.description ?? '')
    setDeleteId(null)
    setError('')
  }

  const submitEdit = async (e: FormEvent, space: Space) => {
    e.preventDefault()
    const name = editName.trim()
    if (!name || busy) return
    setBusy(true)
    setError('')
    try {
      await updateSpace(space.id, { name, description: editDescription.trim() })
      setEditId(null)
    } catch (err) {
      setError(message(err, 'Could not update space'))
    } finally {
      setBusy(false)
    }
  }

  const confirmDelete = async (space: Space) => {
    if (busy) return
    setBusy(true)
    setError('')
    try {
      await deleteSpace(space.id)
      setDeleteId(null)
    } catch (err) {
      setError(message(err, 'Could not delete space'))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="space-wrap" ref={wrapRef}>
      <button
        type="button"
        className={`space-trigger ${open ? 'on' : ''}`}
        aria-label="Switch space"
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={openMenu}
      >
        {selectedSpace ? (
          <Layers size={15} aria-hidden="true" />
        ) : (
          <Globe size={15} aria-hidden="true" />
        )}
        <span className="space-trigger-label">
          {selectedSpace ? selectedSpace.name : 'Global'}
        </span>
        <ChevronDown
          size={13}
          aria-hidden="true"
          className={`space-chev ${open ? 'open' : ''}`}
        />
      </button>

      {open && (
        <>
          <div className="menu-backdrop" onClick={closeMenu} />
          <div className="space-menu" role="menu" aria-label="Spaces">
            <div className="space-menu-head">
              <span className="space-eyebrow">Spaces</span>
              <button
                type="button"
                className="space-close"
                aria-label="Close spaces"
                onClick={closeMenu}
              >
                <X size={14} />
              </button>
            </div>

            {loadError && (
              <div className="space-error" role="alert">
                <span>{loadError}</span>
                <button type="button" className="space-link" onClick={() => void refresh()}>
                  Retry
                </button>
              </div>
            )}

            <div className="space-list">
              <button
                type="button"
                role="menuitemradio"
                aria-checked={selected === GLOBAL_SPACE}
                className={`space-row ${selected === GLOBAL_SPACE ? 'selected' : ''}`}
                onClick={() => choose(GLOBAL_SPACE)}
              >
                <span className="space-row-icon">
                  <Globe size={15} aria-hidden="true" />
                </span>
                <span className="space-row-text">
                  <b>Global</b>
                  <span>All spaces together</span>
                </span>
                {selected === GLOBAL_SPACE && (
                  <Check size={14} className="space-check" aria-hidden="true" />
                )}
              </button>

              {spaces.map((space) => {
                const isSelected = selected === space.id
                const isEditing = editId === space.id
                const isDeleting = deleteId === space.id

                if (isEditing) {
                  return (
                    <form
                      className="space-form space-inline-form"
                      key={space.id}
                      onSubmit={(e) => void submitEdit(e, space)}
                    >
                      <input
                        className="space-input"
                        value={editName}
                        onChange={(e) => setEditName(e.target.value)}
                        maxLength={100}
                        placeholder="Space name"
                        aria-label="Space name"
                        autoFocus
                        disabled={busy}
                      />
                      <input
                        className="space-input"
                        value={editDescription}
                        onChange={(e) => setEditDescription(e.target.value)}
                        maxLength={500}
                        placeholder="Description (optional)"
                        aria-label="Space description"
                        disabled={busy}
                      />
                      <div className="space-form-actions">
                        <button
                          type="submit"
                          className="space-btn primary"
                          disabled={busy || !editName.trim()}
                        >
                          {busy ? <Loader2 size={12} className="spin" /> : 'Save'}
                        </button>
                        <button
                          type="button"
                          className="space-btn"
                          onClick={() => setEditId(null)}
                          disabled={busy}
                        >
                          Cancel
                        </button>
                      </div>
                    </form>
                  )
                }

                return (
                  <div
                    className={`space-item ${isSelected ? 'selected' : ''}`}
                    key={space.id}
                  >
                    <button
                      type="button"
                      role="menuitemradio"
                      aria-checked={isSelected}
                      className={`space-row ${isSelected ? 'selected' : ''}`}
                      onClick={() => choose(space.id)}
                    >
                      <span className="space-row-icon">
                        <Layers size={15} aria-hidden="true" />
                      </span>
                      <span className="space-row-text">
                        <b>
                          {space.name}
                          {space.is_default && (
                            <span className="space-lock" title="Default space">
                              <Lock size={10} aria-hidden="true" /> Default
                            </span>
                          )}
                        </b>
                        {space.description && <span>{space.description}</span>}
                      </span>
                      {isSelected && (
                        <Check size={14} className="space-check" aria-hidden="true" />
                      )}
                    </button>

                    {!space.is_default && !isDeleting && (
                      <div className="space-row-actions">
                        <button
                          type="button"
                          className="space-icon-btn"
                          aria-label={`Edit ${space.name}`}
                          title="Edit space"
                          onClick={() => beginEdit(space)}
                        >
                          <Pencil size={13} />
                        </button>
                        <button
                          type="button"
                          className="space-icon-btn danger"
                          aria-label={`Delete ${space.name}`}
                          title="Delete space"
                          onClick={() => {
                            setDeleteId(space.id)
                            setEditId(null)
                            setError('')
                          }}
                        >
                          <Trash2 size={13} />
                        </button>
                      </div>
                    )}

                    {isDeleting && (
                      <div className="space-confirm" role="group" aria-label="Confirm delete">
                        <span>
                          Delete <b>{space.name}</b> and everything in it?
                        </span>
                        <div className="space-form-actions">
                          <button
                            type="button"
                            className="space-btn danger"
                            onClick={() => void confirmDelete(space)}
                            disabled={busy}
                          >
                            {busy ? <Loader2 size={12} className="spin" /> : 'Delete'}
                          </button>
                          <button
                            type="button"
                            className="space-btn"
                            onClick={() => setDeleteId(null)}
                            disabled={busy}
                          >
                            Cancel
                          </button>
                        </div>
                      </div>
                    )}
                  </div>
                )
              })}
            </div>

            {error && (
              <div className="space-error" role="alert">
                <span>{error}</span>
              </div>
            )}

            {!creating ? (
              <button
                type="button"
                className="space-add"
                onClick={() => {
                  setCreating(true)
                  setEditId(null)
                  setDeleteId(null)
                  setError('')
                }}
              >
                <Plus size={14} aria-hidden="true" /> New space
              </button>
            ) : (
              <form className="space-form space-create-form" onSubmit={submitCreate}>
                <input
                  className="space-input"
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                  maxLength={100}
                  placeholder="Space name"
                  aria-label="New space name"
                  autoFocus
                  disabled={busy}
                />
                <input
                  className="space-input"
                  value={newDescription}
                  onChange={(e) => setNewDescription(e.target.value)}
                  maxLength={500}
                  placeholder="Description (optional)"
                  aria-label="New space description"
                  disabled={busy}
                />
                <div className="space-form-actions">
                  <button
                    type="submit"
                    className="space-btn primary"
                    disabled={busy || !newName.trim()}
                  >
                    {busy ? <Loader2 size={12} className="spin" /> : 'Create'}
                  </button>
                  <button
                    type="button"
                    className="space-btn"
                    onClick={() => {
                      setCreating(false)
                      setNewName('')
                      setNewDescription('')
                      setError('')
                    }}
                    disabled={busy}
                  >
                    Cancel
                  </button>
                </div>
              </form>
            )}
          </div>
        </>
      )}
    </div>
  )
}
