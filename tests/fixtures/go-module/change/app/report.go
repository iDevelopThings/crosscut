package main

import "example.com/fixture/shapes"

// Report scales a square of side 3.
func Report() float64 { return shapes.Scale(shapes.Square{Side: 3}, 1) }
