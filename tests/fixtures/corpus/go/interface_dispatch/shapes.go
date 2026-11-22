package demo

type Shape interface {
	Area() float64
}

type Circle struct{ R float64 }

func (c Circle) Area() float64 { return c.R }

type Square struct{ S float64 }

func (s Square) Area() float64 { return s.S }

func Measure(shape Shape) float64 {
	return shape.Area()
}
