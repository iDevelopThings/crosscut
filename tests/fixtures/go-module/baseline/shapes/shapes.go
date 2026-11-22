package shapes

// Unit is the unit square.
func Unit() Square { return Square{Side: 1} }

// Square is a square.
type Square struct{ Side float64 }

// Area is the square's area.
func (s Square) Area() float64 { return s.Side * s.Side }

// Scale multiplies a square's area.
func Scale(s Square, k float64) float64 { return s.Area() * k }
