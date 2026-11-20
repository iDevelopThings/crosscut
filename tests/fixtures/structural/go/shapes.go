package shapes

import (
	"fmt"
	m "math"
)

// Größe is not ASCII.
const Pi = m.Pi

var registry = map[string]Shape{}

var (
	defaultShape Shape
	count, limit int
)

type Shape interface {
	Area() float64
	fmt.Stringer
}

type Circle struct {
	Base
	*Named
	Radius float64
}

type Radius = float64

func NewCircle(r float64) *Circle {
	c := &Circle{Radius: r}
	register("circle", c)
	return c
}

func (c *Circle) Area() float64 {
	return m.Pi * c.Radius * c.Radius
}

func register(name string, s Shape) {
	registry[name] = s
	fmt.Println(name)
}
