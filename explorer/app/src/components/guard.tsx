import { Component, type ReactNode } from 'react';

import { Button } from '@/components/ui/button';

interface Props {
  what: string;
  children: ReactNode;
  /** Try again when this changes. */
  reset?: unknown;
}

/** Says so when what is inside fails to render, which would leave the page blank otherwise. */
export class Guard extends Component<Props, { error?: string }> {
  override state: { error?: string } = {};

  static getDerivedStateFromError(e: unknown) {
    return { error: e instanceof Error ? e.message : String(e) };
  }

  override componentDidUpdate(before: Props) {
    if (this.state.error !== undefined && before.reset !== this.props.reset) this.setState({ error: undefined });
  }

  override render() {
    if (this.state.error === undefined) return this.props.children;
    return (
      <div role="alert" className="flex flex-wrap items-center gap-3 border-t bg-background p-3 text-sm">
        <p className="mr-auto">
          <span className="font-medium text-destructive">{this.props.what} can't be shown because of a bug.</span> <span className="text-muted-foreground">{this.state.error}</span>
        </p>
        <Button variant="outline" size="sm" onClick={() => this.setState({ error: undefined })}>
          Try again
        </Button>
        <Button variant="outline" size="sm" onClick={() => location.reload()}>
          Reload the page
        </Button>
      </div>
    );
  }
}
