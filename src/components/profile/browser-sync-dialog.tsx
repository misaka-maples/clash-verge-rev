import { ExpandMoreRounded } from '@mui/icons-material'
import {
  Accordion,
  AccordionDetails,
  AccordionSummary,
  Button,
  Chip,
  MenuItem,
  Stack,
  TextField,
  Typography,
} from '@mui/material'
import { useLockFn } from 'ahooks'
import { useCallback, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'

import { BaseDialog } from '@/components/base'
import type {
  BrowserSubscriptionStatus,
  WebviewProxyMode,
} from '@/services/bindings'
import {
  checkWebviewSubscription,
  disableWebviewSubscription,
  getBrowserSubscriptionStatus,
  openWebviewSubscriptionSetup,
  pairBrowserSubscription,
  revokeBrowserSubscription,
  updateWebviewSubscriptionConfig,
} from '@/services/cmds'
import { mutate } from '@/services/mutate'
import { showNotice } from '@/services/notice-service'

interface Props {
  uid: string
  onClose: () => void
}

const INTERVAL_OPTIONS = [5, 15, 30, 60, 180, 360]

export const BrowserSyncDialog = ({ uid, onClose }: Props) => {
  const { t } = useTranslation()
  const [status, setStatus] = useState<BrowserSubscriptionStatus | null>(null)
  const [panelUrl, setPanelUrl] = useState('')
  const panelUrlDirtyRef = useRef(false)
  const [code, setCode] = useState('')
  const [working, setWorking] = useState(false)

  const loadStatus = useCallback(async () => {
    try {
      const next = await getBrowserSubscriptionStatus(uid)
      setStatus(next)
      if (!panelUrlDirtyRef.current) {
        setPanelUrl(next.panel_url)
      }
    } catch {
      // Profile validation errors are surfaced when user triggers an action.
    }
  }, [uid])

  useEffect(() => {
    panelUrlDirtyRef.current = false
    void loadStatus()
    const timer = window.setInterval(() => {
      void loadStatus()
    }, 2000)
    return () => window.clearInterval(timer)
  }, [loadStatus])

  const savePanelUrl = useLockFn(async () => {
    const trimmed = panelUrl.trim()
    if (!panelUrlDirtyRef.current || trimmed === (status?.panel_url ?? '')) {
      panelUrlDirtyRef.current = false
      return
    }
    if (!trimmed) {
      panelUrlDirtyRef.current = false
      setPanelUrl(status?.panel_url ?? '')
      return
    }
    setWorking(true)
    try {
      const result = await mutate(
        () => updateWebviewSubscriptionConfig(uid, trimmed, null, null),
        {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        },
      )
      if (result.ok) {
        panelUrlDirtyRef.current = false
        setStatus(result.value)
        setPanelUrl(result.value.panel_url)
      } else {
        showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
    } finally {
      setWorking(false)
    }
  })

  const openSetup = useLockFn(async () => {
    const targetUrl = panelUrl.trim()
    if (!targetUrl) {
      showNotice.error(t('profiles.modals.browserSync.panelUrlRequired'))
      return
    }
    setWorking(true)
    try {
      const proxyMode: WebviewProxyMode = status?.proxy_mode ?? 'direct'
      const result = await mutate(
        () => openWebviewSubscriptionSetup(uid, targetUrl, proxyMode),
        {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        },
      )
      if (result.ok) {
        panelUrlDirtyRef.current = false
        await loadStatus()
      } else {
        showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
    } finally {
      setWorking(false)
    }
  })

  const runCheck = useLockFn(async () => {
    setWorking(true)
    try {
      const result = await mutate(() => checkWebviewSubscription(uid), {
        id: `browser-subscription:${uid}`,
        errorNotice: false,
      })
      if (result.ok) {
        setStatus(result.value)
      } else {
        showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
    } finally {
      setWorking(false)
    }
  })

  const changeProxyMode = useLockFn(async (mode: WebviewProxyMode) => {
    setWorking(true)
    try {
      const result = await mutate(
        () => updateWebviewSubscriptionConfig(uid, null, mode, null),
        {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        },
      )
      if (result.ok) {
        setStatus(result.value)
      } else {
        showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
    } finally {
      setWorking(false)
    }
  })

  const changeInterval = useLockFn(async (minutes: number) => {
    setWorking(true)
    try {
      const result = await mutate(
        () => updateWebviewSubscriptionConfig(uid, null, null, minutes),
        {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        },
      )
      if (result.ok) {
        setStatus(result.value)
      } else {
        showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
    } finally {
      setWorking(false)
    }
  })

  const stopSync = useLockFn(async (clearSession: boolean) => {
    setWorking(true)
    try {
      const result = await mutate(
        () => disableWebviewSubscription(uid, clearSession),
        {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        },
      )
      if (result.ok) {
        setStatus(result.value)
        if (!panelUrlDirtyRef.current) {
          setPanelUrl(result.value.panel_url)
        }
        showNotice.success(
          t(
            clearSession
              ? 'profiles.modals.browserSync.clearedNotice'
              : 'profiles.modals.browserSync.disabledNotice',
          ),
        )
      } else {
        showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.webviewFailed'))
    } finally {
      setWorking(false)
    }
  })

  const changePairing = useLockFn(async (pair: boolean) => {
    setWorking(true)
    try {
      if (pair) {
        const result = await mutate(() => pairBrowserSubscription(uid), {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        })
        if (result.ok) setCode(JSON.stringify(result.value))
      } else {
        const result = await mutate(() => revokeBrowserSubscription(uid), {
          id: `browser-subscription:${uid}`,
          errorNotice: false,
        })
        if (result.ok) {
          setCode('')
          showNotice.success(t('profiles.modals.browserSync.revoked'))
          await loadStatus()
        }
      }
    } catch {
      showNotice.error(t('profiles.modals.browserSync.failed'))
    } finally {
      setWorking(false)
    }
  })

  const statusKey = status?.checking
    ? 'checking'
    : status?.last_status ||
      (status?.locator
        ? status.verified
          ? 'verified'
          : 'checking'
        : 'not_configured')

  const statusText = t(
    `profiles.modals.browserSync.status.${statusKey}` as never,
    { defaultValue: statusKey },
  )

  const statusColor =
    statusKey === 'verified' ||
    statusKey === 'unchanged' ||
    statusKey === 'updated'
      ? 'success'
      : statusKey === 'checking' || statusKey === 'not_configured'
        ? 'default'
        : 'warning'

  return (
    <BaseDialog
      open
      title={t('profiles.modals.browserSync.title')}
      cancelBtn={t('shared.actions.close')}
      disableCancel={working}
      disableOk
      onCancel={onClose}
      onClose={working ? undefined : onClose}
    >
      <Stack spacing={2}>
        <Typography variant="body2">
          {t('profiles.modals.browserSync.webviewInstructions')}
        </Typography>

        <TextField
          fullWidth
          size="small"
          label={t('profiles.modals.browserSync.panelUrlLabel')}
          placeholder={t('profiles.modals.browserSync.panelUrlPlaceholder')}
          value={panelUrl}
          disabled={working}
          onChange={(event) => {
            panelUrlDirtyRef.current = true
            setPanelUrl(event.target.value)
          }}
          onBlur={() => void savePanelUrl()}
        />

        <TextField
          select
          size="small"
          label={t('profiles.modals.browserSync.proxyModeLabel')}
          value={status?.proxy_mode ?? 'direct'}
          disabled={working}
          onChange={(event) =>
            void changeProxyMode(event.target.value as WebviewProxyMode)
          }
        >
          <MenuItem value="direct">
            {t('profiles.modals.browserSync.proxyModes.direct')}
          </MenuItem>
          <MenuItem value="clash">
            {t('profiles.modals.browserSync.proxyModes.clash')}
          </MenuItem>
        </TextField>

        <Stack
          direction="row"
          spacing={1}
          sx={{ alignItems: 'center', flexWrap: 'wrap' }}
        >
          <Typography variant="body2" color="text.secondary">
            {t('profiles.modals.browserSync.statusLabel')}:
          </Typography>
          <Chip size="small" color={statusColor} label={statusText} />
        </Stack>

        {status?.locator && (
          <Typography
            variant="caption"
            color="text.secondary"
            sx={{ wordBreak: 'break-all' }}
          >
            {t('profiles.modals.browserSync.locatorLabel')}:{' '}
            {status.locator.field} ({status.locator.selector}
            {status.locator.trigger_selector
              ? ` | trigger: ${status.locator.trigger_selector}`
              : ''}
            )
          </Typography>
        )}

        {status?.locator && status.target_url && (
          <Typography
            variant="caption"
            color="text.secondary"
            sx={{ wordBreak: 'break-all' }}
          >
            {t('profiles.modals.browserSync.targetUrlLabel')}:{' '}
            {status.target_url}
          </Typography>
        )}

        {status?.last_checked_at && (
          <Typography variant="caption" color="text.secondary">
            {t('profiles.modals.browserSync.lastCheckedLabel')}:{' '}
            {new Date(status.last_checked_at * 1000).toLocaleString()}
          </Typography>
        )}

        <TextField
          select
          size="small"
          label={t('profiles.modals.browserSync.intervalLabel')}
          value={status?.interval_minutes ?? 30}
          disabled={working}
          onChange={(event) => void changeInterval(Number(event.target.value))}
        >
          {INTERVAL_OPTIONS.map((minutes) => (
            <MenuItem key={minutes} value={minutes}>
              {minutes}
            </MenuItem>
          ))}
        </TextField>

        <Stack
          direction="row"
          spacing={1}
          useFlexGap
          sx={{ flexWrap: 'wrap' }}
        >
          <Button
            variant="contained"
            disabled={working}
            onClick={() => void openSetup()}
          >
            {t('profiles.modals.browserSync.openLoginWindow')}
          </Button>
          <Button
            variant="outlined"
            disabled={working || !status?.locator || status.checking}
            onClick={() => void runCheck()}
          >
            {t('profiles.modals.browserSync.checkNow')}
          </Button>
          {status?.webview_enabled && (
            <Button
              disabled={working}
              onClick={() => void stopSync(false)}
            >
              {t('profiles.modals.browserSync.stopSync')}
            </Button>
          )}
          <Button
            color="warning"
            disabled={working}
            onClick={() => void stopSync(true)}
          >
            {t('profiles.modals.browserSync.clearSession')}
          </Button>
        </Stack>

        <Accordion disableGutters elevation={0} variant="outlined">
          <AccordionSummary expandIcon={<ExpandMoreRounded />}>
            <Typography variant="body2">
              {t('profiles.modals.browserSync.firefoxAccordion')}
            </Typography>
          </AccordionSummary>
          <AccordionDetails>
            <Stack spacing={1.5}>
              <Typography variant="body2" color="text.secondary">
                {t('profiles.modals.browserSync.instructions')}
              </Typography>
              {code && (
                <TextField
                  fullWidth
                  label={t('profiles.modals.browserSync.code')}
                  multiline
                  value={code}
                  slotProps={{ input: { readOnly: true } }}
                  onFocus={(event) => event.target.select()}
                />
              )}
              <Stack direction="row" spacing={1}>
                <Button
                  size="small"
                  variant="outlined"
                  disabled={working}
                  onClick={() => void changePairing(true)}
                >
                  {t('profiles.modals.browserSync.generate')}
                </Button>
                <Button
                  size="small"
                  disabled={working}
                  onClick={() => void changePairing(false)}
                >
                  {t('profiles.modals.browserSync.revoke')}
                </Button>
              </Stack>
            </Stack>
          </AccordionDetails>
        </Accordion>
      </Stack>
    </BaseDialog>
  )
}
