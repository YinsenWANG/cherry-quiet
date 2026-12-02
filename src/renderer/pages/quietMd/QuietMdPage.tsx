import type { FC } from 'react'
import { useTranslation } from 'react-i18next'

const QUIET_MD_IFRAME_SRC = 'cherry-quiet://app/'   // 不指定 ?lib，用 quiet.md 默认库名 han-meimei（与随包示例库一致）

const QuietMdPage: FC = () => {
  const { t } = useTranslation()

  return (
    <div className="flex h-full w-full flex-col overflow-hidden bg-background" data-ui="quiet-md.view">
      <div
        className="flex shrink-0 items-center border-b border-border bg-muted/50 px-3 py-1.5 text-xs text-muted-foreground"
        data-ui="quiet-md.banner">
        {t('quiet_md.demo_banner')}
      </div>
      <iframe
        allow="clipboard-read; clipboard-write"
        className="min-h-0 w-full flex-1 border-0"
        data-ui="quiet-md.iframe"
        sandbox="allow-scripts allow-same-origin"
        src={QUIET_MD_IFRAME_SRC}
        title={t('quiet_md.title')}
      />
    </div>
  )
}

export default QuietMdPage
