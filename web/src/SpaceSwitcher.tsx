import { useEffect, useRef, useState, type FormEvent } from 'react'
import { createPortal } from 'react-dom'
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
  const dialogRef = useRef<HTMLDivElement>(null)
  const cancelDeleteRef = useRef<HTMLButtonElement>(null)
  const deleteReturnFocusRef = useRef<HTMLElement | null>(null)
  const deleteTarget = deleteId ? spaces.find((space) => space.id === deleteId) ?? null : null

  useEffect(() => {
    if (!open) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !deleteId) {
        e.stopPropagation()
        closeMenu()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [open, deleteId])

  useEffect(() => {
    if (!deleteId) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        e.stopImmediatePropagation()
        if (!busy) setDeleteId(null)
        return
      }
      if (e.key !== 'Tab') return
      const root = dialogRef.current
      if (!root) return
      const focusables = Array.from(
        root.querySelectorAll<HTMLElement>('button:not(:disabled), [href], input:not(:disabled), [tabindex]:not([tabindex="-1"])'),
      )
      if (focusables.length === 0) {
        e.preventDefault()
        return
      }
      const first = focusables[0]
      const last = focusables[focusables.length - 1]
      const active = document.activeElement
      e.stopImmediatePropagation()
      if (e.shiftKey) {
        if (active === first || !root.contains(active)) {
          e.preventDefault()
          last.focus()
        }
      } else if (active === last || !root.contains(active)) {
        e.preventDefault()
        first.focus()
      }
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  }, [deleteId, busy])

  useEffect(() => {
    if (!deleteId) {
      const target = deleteReturnFocusRef.current
      deleteReturnFocusRef.current = null
      if (target?.isConnected) target.focus()
      return
    }
    const frame = window.requestAnimationFrame(() => cancelDeleteRef.current?.focus())
    return () => window.cancelAnimationFrame(frame)
  }, [deleteId])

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
    <>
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

                    {!space.is_default && (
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
                            deleteReturnFocusRef.current =
                              document.activeElement instanceof HTMLElement
                                ? document.activeElement
                                : null
                            setDeleteId(space.id)
                            setEditId(null)
                            setError('')
                          }}
                        >
                          <Trash2 size={13} />
                        </button>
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
    {deleteTarget &&
      createPortal(
        <div
          className="dialog-backdrop"
          onMouseDown={(e) => {
            if (e.target === e.currentTarget && !busy) setDeleteId(null)
          }}
        >
          <div
            ref={dialogRef}
            className="space-dialog"
            role="alertdialog"
            aria-modal="true"
            aria-labelledby="space-delete-title"
            aria-describedby="space-delete-description"
          >
            <span className="space-dialog-icon" aria-hidden="true">
              <Trash2 size={18} />
            </span>
            <span className="space-eyebrow">Delete space</span>
            <h2 id="space-delete-title">Delete {deleteTarget.name}?</h2>
            <p id="space-delete-description">
              This permanently removes the space and all memories, documents, and graph
              relations inside it. This action cannot be undone.
            </p>
            {error && (
              <div className="space-error" role="alert">
                <span>{error}</span>
              </div>
            )}
            <div className="space-dialog-actions">
              <button
                ref={cancelDeleteRef}
                type="button"
                className="btn ghost"
                onClick={() => setDeleteId(null)}
                disabled={busy}
              >
                Cancel
              </button>
              <button
                type="button"
                className="btn danger"
                onClick={() => void confirmDelete(deleteTarget)}
                disabled={busy}
              >
                {busy ? (
                  <Loader2 size={13} className="spin" aria-hidden="true" />
                ) : (
                  <Trash2 size={13} aria-hidden="true" />
                )}
                {busy ? 'Deleting' : 'Delete space'}
              </button>
            </div>
          </div>
        </div>,
        document.body,
      )}
    </>
  )
}
