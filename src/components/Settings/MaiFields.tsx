import { useTranslation } from 'react-i18next'
import { useAppStore } from '../../stores/appStore'
import { FormField } from './shared/FormField'

export function MaiFields({ onChange }: { onChange: () => void }) {
  const { t } = useTranslation()
  const config = useAppStore((s) => s.config)
  const updateConfig = useAppStore((s) => s.updateConfig)
  const inputClass =
    'w-full px-3 py-2.5 bg-bg-secondary border border-border rounded-[10px] text-[13px] text-text-primary outline-none focus:border-border-focus transition-colors'

  return (
    <>
      <FormField label={t('settings.maiEndpoint')}>
        <input
          aria-label={t('settings.maiEndpoint')}
          value={config.stt_mai_endpoint ?? ''}
          onChange={(e) => {
            updateConfig({ stt_mai_endpoint: e.target.value })
            onChange()
          }}
          placeholder="https://your-resource.services.ai.azure.com"
          className={inputClass}
        />
      </FormField>
      <FormField label={t('settings.azureDeploymentName')}>
        <input
          aria-label={t('settings.azureDeploymentName')}
          value={config.stt_mai_deployment ?? ''}
          onChange={(e) => {
            updateConfig({ stt_mai_deployment: e.target.value })
            onChange()
          }}
          placeholder={t('settings.azureDeploymentPlaceholder')}
          className={inputClass}
        />
        <p className="mt-1.5 text-[11px] text-text-tertiary">{t('settings.maiHint')}</p>
      </FormField>
    </>
  )
}
