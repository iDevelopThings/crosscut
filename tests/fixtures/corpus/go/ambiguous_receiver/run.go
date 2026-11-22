package demo

type Printer struct{}

func (p *Printer) Run() {}

type Runner struct{}

func (r *Runner) Run() {}

func Go(printer *Printer) {
	printer.Run()
}
