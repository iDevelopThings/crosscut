module;
#include <vector>
#include "legacy.h"
export module Shapes:Box;

import std;
import :Point;
export import Shapes.Math;

export namespace shapes::solid {
class Lid;

enum class Side { Top, Bottom };

struct Base {
    virtual ~Base() = default;
    virtual void Draw() const = 0;
};

class Box : public Base, private detail::Counted<Box> {
public:
    Box();
    explicit Box(int width, int height = 1);
    ~Box() override;
    void Draw() const override;
    void Fill(int color);
    void Fill(int color, float alpha);
    int Width() const { return Width_; }
    template <typename T> T As() const;
    friend bool operator==(const Box& a, const Box& b) { return a.Width_ == b.Width_; }

private:
    int Width_ = 0;
    std::unique_ptr<Lid> Lid_;
    std::vector<Side> Sides_;
};

using BoxList = std::vector<Box>;
void Log(const char* text, ...);
int Area(const Box& box);
constexpr int MaxSides = 6;
}
