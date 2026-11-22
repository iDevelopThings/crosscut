package shapes

type Circle struct {
	Radius float64
}

func NewCircle(r float64) *Circle {
	return &Circle{Radius: r}
}

func (c *Circle) Area() float64 {
	return 3.14 * square(c.Radius)
}

func square(x float64) float64 {
	return x * x
}

func Total() float64 {
	return NewCircle(1).Area()
}
