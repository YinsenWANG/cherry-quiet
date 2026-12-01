import { createFileRoute } from '@tanstack/react-router'

import QuietMdPage from '@renderer/pages/quietMd/QuietMdPage'

export const Route = createFileRoute('/app/quiet-md')({
  component: QuietMdRoute
})

function QuietMdRoute() {
  return <QuietMdPage />
}
